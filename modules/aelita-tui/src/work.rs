//! 一个工作标识对应一份会话或命令输出。任务区、历史条目和详情页共享这份内容。
// 命令及子代理的展示移植自上游 scrollback/blocks 与 views/tasks_pane，见 NOTICE。

use crate::render::{
    dock::{self, DockRow, Section},
    line_utils::truncate_line,
    terminal_output::render_terminal_lines,
    turn_status::format_duration,
    wrapping::word_wrap_lines,
};
use crate::{Options, content::label, protocol::*, transcript::Transcript};
use ratatui::{
    style::Color,
    text::{Line, Span},
};
use std::time::Duration;

pub(crate) struct Work {
    pub id: WorkId,
    pub description: String,
    pub body: WorkBody,
    pub background: bool,
    pub activity: Option<String>,
    pub result: Option<WorkFinished>,
    pub block: usize,
    started: Duration,
    restored: Duration,
}

/// 命令输出只在新数据到达时重新解析。计时器刷新和详情滚动复用同一份终端行。
pub(crate) struct Shell {
    pub spec: Execution,
    pub raw: String,
    pub rows: Vec<Line<'static>>,
    pub dirty: bool,
}

pub(crate) enum WorkBody {
    Agent(Subagent, Box<Transcript>),
    Shell(Shell),
}

impl Work {
    pub fn new(start: WorkStarted, block: usize, now: Duration) -> Self {
        let body = match start.kind {
            WorkKind::Subagent(spec) => WorkBody::Agent(spec, Box::new(Transcript::new())),
            WorkKind::Command(spec) => WorkBody::Shell(Shell {
                spec,
                raw: String::new(),
                rows: Vec::new(),
                dirty: true,
            }),
        };
        Self {
            id: start.id,
            body,
            description: start.description,
            background: start.background,
            activity: None,
            result: None,
            block,
            started: now,
            restored: Duration::from_millis(start.elapsed_ms),
        }
    }

    pub fn section(&self) -> Section {
        match self.body {
            WorkBody::Shell(_) => Section::Tasks,
            WorkBody::Agent(..) => Section::Subagents,
        }
    }

    pub fn foreground(&self) -> bool {
        self.result.is_none() && !self.background && self.section() == Section::Tasks
    }

    pub fn elapsed(&self, now: Duration) -> Duration {
        match &self.result {
            Some(result) => Duration::from_millis(result.elapsed_ms),
            None => self
                .restored
                .saturating_add(now.saturating_sub(self.started)),
        }
    }

    pub fn outcome(&self) -> &'static str {
        match self.result.as_ref().map(|r| r.outcome) {
            Some(ToolOutcome::Succeeded) => "completed",
            Some(ToolOutcome::Failed) => "failed",
            Some(ToolOutcome::Cancelled) => "cancelled",
            Some(ToolOutcome::Denied) => "denied",
            None => "running",
        }
    }

    pub fn dock_row(&self, now: Duration) -> DockRow {
        let elapsed = dock::format_elapsed(self.elapsed(now).as_millis() as u64);
        let (kind, meta) = match &self.body {
            WorkBody::Shell(_) => ("Run".to_owned(), elapsed),
            WorkBody::Agent(spec, _) => (
                label(&spec.role).into_owned(),
                match &spec.model {
                    Some(model) => format!("{} {elapsed}", label(model)),
                    None => elapsed,
                },
            ),
        };
        let running = self.result.is_none();
        DockRow {
            kind,
            meta,
            description: label(&self.description).into_owned(),
            activity: if running {
                self.activity.as_deref().map(|s| label(s).into_owned())
            } else {
                Some(self.outcome().to_owned())
            },
            killable: running,
            openable: true,
            spinning: running,
        }
    }

    /// 历史保留终态、退出码和耗时。后台任务的完整输出在详情页中查看。
    pub fn history(
        &mut self,
        width: usize,
        opts: &Options,
        folded: bool,
    ) -> (Line<'static>, Vec<Line<'static>>, Color) {
        let theme = &opts.theme;
        let accent = match self.result.as_ref().map(|r| r.outcome) {
            Some(ToolOutcome::Succeeded) => theme.accent_success,
            Some(ToolOutcome::Failed) => theme.accent_error,
            Some(ToolOutcome::Denied | ToolOutcome::Cancelled) => theme.warning,
            None => theme.accent_running,
        };
        let state = match &self.result {
            Some(result) => {
                let elapsed = format_duration(Duration::from_millis(result.elapsed_ms));
                let mut text = format!("{} in {elapsed}", self.outcome());
                for code in result.exit_code.iter() {
                    text.push_str(&format!(" (exit {code})"));
                }
                text
            }
            None if self.background => "started".to_owned(),
            None => "running".to_owned(),
        };
        let mut rows = Vec::new();
        let description = label(&self.description);
        let mut title = match &mut self.body {
            WorkBody::Shell(shell) if !self.background => {
                let marker = if folded { "▸ Run " } else { "▾ Run " };
                let user_command = shell.spec.user_initiated;
                let mut title = Line::styled(marker, theme.fg(accent));
                if user_command {
                    title.push_span(Span::styled("(user) ", theme.muted()));
                }
                if user_command || description.is_empty() {
                    let mut physical = shell.spec.command.lines();
                    for first in physical.next().into_iter() {
                        title.spans.extend(command_line(first, "", opts).spans);
                    }
                    if !folded {
                        // 先给打开按钮留出列宽，再换行，防止长命令的换行处被省略号覆盖。
                        let command_width = if width >= 5 { width - 4 } else { width };
                        let mut wrapped = word_wrap_lines([&title], command_width).into_iter();
                        title = wrapped.next().unwrap_or(title);
                        rows.extend(wrapped);
                        for line in physical {
                            rows.extend(word_wrap_lines([command_line(line, "  ", opts)], width));
                        }
                    }
                } else {
                    title.push_span(Span::styled(description.into_owned(), theme.primary()));
                    if !folded {
                        for (i, line) in shell.spec.command.lines().enumerate() {
                            let prefix = if i == 0 { "$ " } else { "  " };
                            rows.extend(word_wrap_lines([command_line(line, prefix, opts)], width));
                        }
                    }
                }
                if folded {
                    return (truncate_line(title, width), rows, accent);
                }
                let expanded = user_command && self.result.is_some();
                let lines = shell.lines(opts);
                if !lines.is_empty() {
                    rows.push(Line::default());
                }
                if lines.len() > 5 && !expanded {
                    rows.extend(word_wrap_lines(lines.iter().take(2), width));
                    rows.push(Line::styled(
                        format!("… +{} lines  [↗]", lines.len() - 5),
                        theme.muted(),
                    ));
                    rows.extend(word_wrap_lines(&lines[lines.len() - 3..], width));
                } else {
                    rows.extend(word_wrap_lines(lines, width));
                }
                if self.result.is_some() {
                    rows.push(Line::styled(state, theme.fg(accent)));
                }
                title
            }
            WorkBody::Shell(_) => Line::from(vec![
                Span::styled(format!("◆ Task {state}: "), theme.fg(accent)),
                Span::styled(description.into_owned(), theme.primary()),
            ]),
            WorkBody::Agent(spec, _) => {
                let mut title = Line::from(vec![
                    Span::styled(format!("◆ Subagent {state}: "), theme.fg(accent)),
                    Span::styled(format!("“{description}”"), theme.primary()),
                ]);
                for activity in self.activity.iter().filter(|_| self.result.is_none()) {
                    title.push_span(Span::styled(
                        format!(" · {}", label(activity)),
                        theme.muted(),
                    ));
                }
                for model in spec.model.iter() {
                    title.push_span(Span::styled(format!(" ({})", label(model)), theme.muted()));
                }
                title
            }
        };
        // 按显示列预留打开按钮，长命令保留完整内容用于详情页。
        if width >= 5 {
            title = truncate_line(title, width - 4);
            title.push_span(Span::styled(" [↗]", theme.dim()));
        }
        (title, rows, accent)
    }
}

impl Shell {
    pub fn lines(&mut self, opts: &Options) -> &[Line<'static>] {
        if self.dirty {
            self.rows = render_terminal_lines(&self.raw, opts.theme.primary())
                .into_iter()
                .map(|row| row.line)
                .collect();
            self.dirty = false;
        }
        &self.rows
    }
}

/// 与原版任务详情共用的命令行着色，缺少语法定义时保留原命令。
pub(crate) fn command_line(command: &str, prefix: &'static str, opts: &Options) -> Line<'static> {
    let theme = &opts.theme;
    let mut line = Line::styled(prefix, theme.muted());
    let text = label(command);
    let spans = opts.syntax.as_ref().and_then(|syntax| {
        let token = if cfg!(windows) { "powershell" } else { "bash" };
        let mut highlighter = syntax.highlight_lines_for_token(token)?;
        match highlighter.highlight_line(&text, &syntax.syntax_set) {
            Ok(parts) => Some(parts.into_iter().map(|(style, s)| {
                let c = style.foreground;
                Span::styled(s.to_owned(), theme.fg(Color::Rgb(c.r, c.g, c.b)))
            })),
            Err(_) => None,
        }
    });
    match spans {
        Some(parts) => line.spans.extend(parts),
        None => line.push_span(Span::styled(text.into_owned(), theme.fg(theme.command))),
    }
    line
}
