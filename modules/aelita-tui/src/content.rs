//! 会话正文。增量渲染和折行边界移植自上游 scrollback/blocks/markdown_content。
// 本文件由 Aelita 从上游终端组件移植并修改，来源与许可见工作区 NOTICE。

use crate::Options;
use crate::markdown::StreamingMarkdownRenderer;
use crate::protocol::{MessageState, OutputStream, Role, ToolOutcome};
use crate::render::{
    Theme,
    diff::{ChangeTag, DiffHunk, diff_hunks_from_strings},
    line_utils::is_unsafe_display_char,
    progress::progress_bar_spans,
    theme::md_style,
    wrapping::word_wrap_lines,
};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use std::borrow::Cow;

/// 单行字段不能带终端控制序列。原始提交、选项标识和搜索词保持原样。
pub(crate) fn label(text: &str) -> Cow<'_, str> {
    if text.contains(is_unsafe_display_char) {
        Cow::Owned(text.replace(is_unsafe_display_char, " "))
    } else {
        Cow::Borrowed(text)
    }
}

/// 保留 Markdown 的换行和缩进，只清理会改变终端显示的字符。
fn markdown_text(text: &str) -> Cow<'_, str> {
    let discard = |c| c != '\n' && c != '\r' && c != '\t' && is_unsafe_display_char(c);
    if text.contains(discard) {
        Cow::Owned(text.replace(discard, " "))
    } else {
        Cow::Borrowed(text)
    }
}

fn plain(text: &str, style: Style, width: usize) -> Vec<Line<'static>> {
    let lines = text.lines().map(|s| Line::styled(label(s), style));
    word_wrap_lines(lines, width)
}

/// 原文的冻结行数和折行后的行数必须分别记账。终态消息需要重新解析整篇文档。
struct Markdown {
    renderer: StreamingMarkdownRenderer,
    frozen: usize,
    wrapped: usize,
}

impl Markdown {
    fn wrap(
        &mut self,
        rows: &mut Vec<Line<'static>>,
        width: usize,
        state: MessageState,
        opts: &Options,
    ) {
        self.renderer.set_max_table_width(Some(width));
        self.renderer.set_pretty(opts.pretty);
        if self.renderer.frozen_lines_count() < self.frozen || state == MessageState::Complete {
            self.frozen = 0;
            self.wrapped = 0;
        }
        match state {
            MessageState::Streaming => self.renderer.render(opts.syntax.as_ref()),
            MessageState::Complete => {
                self.renderer.finish(opts.syntax.as_ref());
            }
        }

        let frozen = self.renderer.frozen_lines_count();
        let lines = self.renderer.view().lines;
        rows.truncate(self.wrapped);
        // 切片边界由同一个解析器给出，重新排版时旧缓存已失效。
        let stable = lines.iter().take(frozen).skip(self.frozen);
        rows.extend(word_wrap_lines(stable, width));
        self.frozen = frozen;
        self.wrapped = rows.len();
        rows.extend(word_wrap_lines(lines.iter().skip(frozen), width));
    }
}

enum Body {
    Plain(String),
    Markdown(Box<Markdown>),
}

pub(crate) struct TextBlock {
    pub role: Role,
    pub state: MessageState,
    body: Body,
}

impl TextBlock {
    pub fn new(role: Role, state: MessageState, text: String, opts: &Options) -> Self {
        let body = match role {
            Role::Assistant | Role::Thought => {
                let style = md_style::style(&opts.theme, opts.color_level);
                let mut renderer = StreamingMarkdownRenderer::new(style, opts.pretty);
                renderer.push(&markdown_text(&text));
                Body::Markdown(Box::new(Markdown {
                    renderer,
                    frozen: 0,
                    wrapped: 0,
                }))
            }
            Role::User | Role::System | Role::Error => Body::Plain(text),
        };
        Self { role, state, body }
    }

    pub fn append(&mut self, fragment: &str) {
        match &mut self.body {
            Body::Plain(text) => text.push_str(fragment),
            Body::Markdown(content) => content.renderer.push(&markdown_text(fragment)),
        }
    }

    fn header(&self, theme: &Theme) -> (&'static str, Color) {
        match self.role {
            Role::User => ("你", theme.accent_user),
            Role::Assistant => ("助手", theme.accent_assistant),
            Role::Thought => ("思考", theme.accent_thinking),
            Role::System => ("系统", theme.accent_system),
            Role::Error => ("错误", theme.accent_error),
        }
    }
}

struct Output {
    stream: OutputStream,
    text: String,
}

struct Change {
    path: String,
    hunks: Vec<DiffHunk>,
}

pub(crate) struct Tool {
    title: String,
    input: Option<String>,
    pub progress: Option<(String, Option<u8>)>,
    pub outcome: Option<ToolOutcome>,
    output: Vec<Output>,
    changes: Vec<Change>,
}

impl Tool {
    pub fn new(title: String, input: Option<String>) -> Self {
        Self {
            title,
            input,
            progress: None,
            outcome: None,
            output: Vec::new(),
            changes: Vec::new(),
        }
    }

    /// 保持 stdout、stderr 的到达顺序，同一流的相邻碎片属于连续文本。
    pub fn append(&mut self, stream: OutputStream, text: String) {
        match self.output.last_mut() {
            Some(last) if last.stream == stream => last.text.push_str(&text),
            Some(_) | None => self.output.push(Output { stream, text }),
        }
    }

    pub fn finish(&mut self, outcome: ToolOutcome, output: Option<String>) {
        self.outcome = Some(outcome);
        self.progress = None;
        let Some(text) = output else { return };
        self.output.clear();
        self.append(OutputStream::Combined, text);
    }

    pub fn change(&mut self, path: String, start_line: usize, before: &str, after: &str) {
        let hunks = diff_hunks_from_strings(before, after, start_line);
        self.changes.push(Change { path, hunks });
    }

    fn header(&self, theme: &Theme) -> (&'static str, Color) {
        match self.outcome {
            None => ("执行中", theme.accent_running),
            Some(ToolOutcome::Succeeded) => ("完成", theme.accent_success),
            Some(ToolOutcome::Failed) => ("失败", theme.accent_error),
            Some(ToolOutcome::Cancelled) => ("已取消", theme.accent_system),
            Some(ToolOutcome::Denied) => ("已拒绝", theme.warning),
        }
    }

    fn wrap(&self, rows: &mut Vec<Line<'static>>, width: usize, theme: &Theme) {
        rows.clear();
        for input in self.input.iter() {
            rows.extend(plain(input, theme.fg(theme.command), width));
        }
        for (status, percent) in self.progress.iter() {
            let mut line = Line::styled(label(status), theme.fg(theme.running));
            for value in percent.iter() {
                let bar_width = width.saturating_sub(line.width() + 7).min(16) as u16;
                line.push_span(" ");
                line.spans.extend(progress_bar_spans(
                    bar_width,
                    f32::from(*value) / 100.0,
                    theme.running,
                    theme.bg_light,
                ));
                line.push_span(format!(" {value}%"));
            }
            rows.extend(word_wrap_lines([line], width));
        }
        for entry in &self.output {
            let style = match entry.stream {
                OutputStream::Stderr => theme.fg(theme.accent_error),
                OutputStream::Stdout | OutputStream::Combined => theme.primary(),
            };
            rows.extend(plain(&entry.text, style, width));
        }
        for change in &self.changes {
            rows.extend(plain(&change.path, theme.fg(theme.path), width));
            for hunk in &change.hunks {
                let lines = hunk.iter().map(|source| {
                    let (sign, number, style) = match source.tag {
                        ChangeTag::Equal => (" ", source.ln, theme.fg(theme.diff_equal_fg)),
                        ChangeTag::Insert => (
                            "+",
                            source.ln,
                            theme.fg(theme.diff_insert_fg).bg(theme.diff_insert_bg),
                        ),
                        ChangeTag::Delete => (
                            "-",
                            source.lo,
                            theme.fg(theme.diff_delete_fg).bg(theme.diff_delete_bg),
                        ),
                    };
                    Line::from(vec![
                        Span::styled(
                            format!("{number:>4} {sign} "),
                            theme.fg(theme.diff_gutter_fg),
                        ),
                        Span::styled(label(source.text.trim_end_matches(['\r', '\n'])), style),
                    ])
                });
                rows.extend(word_wrap_lines(lines, width));
            }
        }
    }
}

pub(crate) enum Content {
    Text(TextBlock),
    Tool(Tool),
    Work(usize),
    Notice(String, Color),
}

/// 每个块保留排版结果。滚动或移动光标不重新解析正文。
pub(crate) struct Block {
    pub content: Content,
    pub top: usize,
    pub folded: bool,
    pub dirty: bool,
    pub accent: Color,
    pub heading: Line<'static>,
    pub rows: Vec<Line<'static>>,
}

impl Block {
    pub fn new(content: Content) -> Self {
        Self {
            content,
            top: 0,
            folded: false,
            dirty: true,
            accent: Color::Reset,
            heading: Line::default(),
            rows: Vec::new(),
        }
    }

    pub fn height(&self) -> usize {
        if self.folded {
            1
        } else {
            usize::from(!self.body_only()) + self.rows.len()
        }
    }

    /// 用户、助手和系统的正文从首行开始，折叠时才显示摘要标题。
    pub fn body_only(&self) -> bool {
        let Content::Text(text) = &self.content else {
            return false;
        };
        !self.folded && text.role != Role::Thought && !self.rows.is_empty()
    }

    pub fn lines(&self) -> impl Iterator<Item = &Line<'static>> {
        std::iter::once(&self.heading)
            .skip(usize::from(self.body_only()))
            .chain(
                self.rows
                    .iter()
                    .take(if self.folded { 0 } else { self.rows.len() }),
            )
    }

    pub fn layout(&mut self, width: usize, opts: &Options, work: &mut [crate::work::Work]) {
        let theme = &opts.theme;
        let marker = if self.folded { "▸ " } else { "▾ " };
        match &mut self.content {
            Content::Work(index) => {
                (self.heading, self.rows, self.accent) =
                    work[*index].history(width, opts, self.folded);
            }
            Content::Notice(text, color) => {
                self.accent = *color;
                self.heading = Line::styled(text.to_owned(), theme.fg(*color));
            }
            Content::Tool(tool) => {
                let (status, accent) = tool.header(theme);
                self.accent = accent;
                self.heading = Line::from(vec![
                    Span::styled(
                        format!("{marker}{}", label(&tool.title)),
                        theme.fg(accent).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(format!("  {status}"), theme.muted()),
                ]);
                if !self.folded {
                    tool.wrap(&mut self.rows, width, theme);
                }
            }
            Content::Text(message) => {
                let (name, accent) = message.header(theme);
                self.accent = accent;
                let title = match (message.role, message.state) {
                    (Role::Thought, MessageState::Streaming) => "Thinking…",
                    (Role::Thought, MessageState::Complete) => "Thought",
                    _ => name,
                };
                self.heading = Line::styled(format!("{marker}{title}"), theme.fg(accent));
                if !self.folded {
                    match &mut message.body {
                        Body::Markdown(markdown) => {
                            markdown.wrap(&mut self.rows, width, message.state, opts)
                        }
                        Body::Plain(text) if message.role == Role::User => {
                            self.rows =
                                plain(text, theme.primary(), width.saturating_sub(2).max(1));
                            for (i, line) in self.rows.iter_mut().enumerate() {
                                let prefix = if i == 0 { "❯ " } else { "  " };
                                line.spans.insert(0, Span::styled(prefix, theme.fg(accent)));
                            }
                        }
                        Body::Plain(text) => self.rows = plain(text, theme.fg(accent), width),
                    }
                }
            }
        }
        self.dirty = false;
    }
}
