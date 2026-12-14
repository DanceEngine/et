//! 按首次出现顺序保存会话。标识只用于定位，多个工具的输出可以交错到达。

use crate::content::{Block, Content, TextBlock, Tool};
use crate::protocol::{
    CallId, ChildEvent, Message, MessageDelta, MessageId, MessageState, ToolCall, WorkId,
    WorkStarted,
};
use crate::render::{
    layout::HorizontalLayout,
    scrollbar::{self, ScrollbarClickResult},
    search::TextMatcher,
};
use crate::work::Work;
use crate::{EventError, Options};
use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use std::collections::HashMap;
use std::time::Duration;

#[derive(Default)]
pub(crate) struct Transcript {
    blocks: Vec<Block>,
    pub work: Vec<Work>,
    messages: HashMap<MessageId, usize>,
    calls: HashMap<CallId, usize>,
    first_dirty: Option<usize>,
    width: usize,
    total: usize,
    area: Rect,
    track: Option<Rect>,
    offset: usize,
    follow: bool,
    pub highlight: Option<usize>,
}

impl Transcript {
    pub fn new() -> Self {
        Self {
            follow: true,
            ..Self::default()
        }
    }

    fn invalidate(&mut self, index: usize) {
        self.first_dirty = Some(self.first_dirty.map_or(index, |old| old.min(index)));
    }

    pub fn notice(&mut self, text: String, color: ratatui::style::Color) {
        self.invalidate(self.blocks.len());
        self.blocks.push(Block::new(Content::Notice(text, color)));
    }

    pub fn start_work(&mut self, start: WorkStarted, now: Duration) -> Result<(), EventError> {
        if self.work.iter().any(|item| item.id == start.id) {
            return Err(EventError::DuplicateWork(start.id));
        }
        let index = self.blocks.len();
        self.invalidate(index);
        self.blocks.push(Block::new(Content::Work(self.work.len())));
        self.work.push(Work::new(start, index, now));
        Ok(())
    }

    pub fn active_work(&mut self, id: &WorkId) -> Result<&mut Work, EventError> {
        let Some(i) = self.work.iter().position(|w| w.id == *id) else {
            return Err(EventError::UnknownWork(id.clone()));
        };
        if self.work[i].result.is_some() {
            return Err(EventError::ClosedWork(id.clone()));
        }
        let index = self.work[i].block;
        self.blocks[index].dirty = true;
        self.invalidate(index);
        Ok(&mut self.work[i])
    }

    pub fn record(&mut self, event: ChildEvent, opts: &Options) -> Result<(), EventError> {
        match event {
            ChildEvent::Message(message) => self.message(message, opts),
            ChildEvent::Append(delta) => self.append(delta)?,
            ChildEvent::Finish(id) => self.finish(id)?,
            ChildEvent::ToolStarted(call) => self.start(call)?,
            ChildEvent::ToolProgress(update) => {
                self.tool(update.id)?.progress = Some((update.status, update.percent))
            }
            ChildEvent::ToolOutput(output) => {
                self.tool(output.id)?.append(output.stream, output.text)
            }
            ChildEvent::ToolFinished(result) => {
                self.tool(result.id)?.finish(result.outcome, result.output)
            }
            ChildEvent::FileChange(change) => self.tool(change.id)?.change(
                change.path,
                change.start_line,
                &change.before,
                &change.after,
            ),
        }
        Ok(())
    }

    pub fn message(&mut self, message: Message, opts: &Options) {
        let body = TextBlock::new(message.role, message.state, message.text, opts);
        let mut block = Block::new(Content::Text(body));
        match self.messages.get(&message.id).copied() {
            Some(index) => {
                // 最终正文替换不改变用户对这个块的折叠选择。
                block.folded = self.blocks[index].folded;
                self.blocks[index] = block;
                self.invalidate(index);
            }
            None => {
                let index = self.blocks.len();
                self.messages.insert(message.id, index);
                self.blocks.push(block);
                self.invalidate(index);
            }
        }
    }

    fn active_message(&mut self, id: MessageId) -> Result<&mut TextBlock, EventError> {
        let Some(&index) = self.messages.get(&id) else {
            return Err(EventError::UnknownMessage(id));
        };
        self.invalidate(index);
        let block = &mut self.blocks[index];
        let Content::Text(text) = &mut block.content else {
            return Err(EventError::UnknownMessage(id));
        };
        if text.state == MessageState::Complete {
            return Err(EventError::ClosedMessage(id));
        }
        block.dirty = true;
        Ok(text)
    }

    pub fn append(&mut self, delta: MessageDelta) -> Result<(), EventError> {
        self.active_message(delta.id)?.append(&delta.text);
        Ok(())
    }

    pub fn finish(&mut self, id: MessageId) -> Result<(), EventError> {
        self.active_message(id)?.state = MessageState::Complete;
        Ok(())
    }

    pub fn start(&mut self, call: ToolCall) -> Result<(), EventError> {
        if self.calls.contains_key(&call.id) {
            return Err(EventError::DuplicateCall(call.id));
        }
        let index = self.blocks.len();
        self.calls.insert(call.id, index);
        self.blocks
            .push(Block::new(Content::Tool(Tool::new(call.title, call.input))));
        self.invalidate(index);
        Ok(())
    }

    pub fn tool(&mut self, id: CallId) -> Result<&mut Tool, EventError> {
        let Some(&index) = self.calls.get(&id) else {
            return Err(EventError::UnknownCall(id));
        };
        self.invalidate(index);
        let block = &mut self.blocks[index];
        let Content::Tool(tool) = &mut block.content else {
            return Err(EventError::UnknownCall(id));
        };
        if tool.outcome.is_some() {
            return Err(EventError::ClosedCall(id));
        }
        block.dirty = true;
        Ok(tool)
    }

    /// 只重算失效块的排版，后续块仅更新起点。窗口宽度变化时所有行重新测量。
    fn layout(&mut self, width: usize, opts: &Options) {
        let resized = self.width != width;
        if resized {
            self.highlight = None;
            self.first_dirty = Some(0);
        }
        let Some(start) = self.first_dirty else {
            return;
        };
        let mut top = match start.checked_sub(1) {
            Some(index) => self.blocks[index].top + self.blocks[index].height() + 1,
            None => 0,
        };
        for block in &mut self.blocks[start..] {
            block.top = top;
            if block.dirty || resized {
                block.layout(width, opts, &mut self.work);
            }
            top += block.height() + 1;
        }
        self.total = top.saturating_sub(1);
        self.width = width;
        self.first_dirty = None;
    }

    fn max_offset(&self) -> usize {
        self.total.saturating_sub(usize::from(self.area.height))
    }

    fn scroll_to(&mut self, row: usize) {
        self.offset = row.min(self.max_offset());
        self.follow = self.offset == self.max_offset();
    }

    pub fn scroll(&mut self, lines: isize) {
        self.scroll_to(self.offset.saturating_add_signed(lines));
    }

    pub fn page(&mut self, direction: isize) {
        self.scroll(direction * self.area.height.saturating_sub(1).max(1) as isize);
    }

    pub fn latest(&mut self) {
        self.scroll_to(self.max_offset());
    }

    pub fn first(&mut self) {
        self.offset = 0;
        self.follow = false;
    }

    pub fn work_at(&self, pos: Position) -> Option<usize> {
        if !self.area.contains(pos)
            || self
                .track
                .is_some_and(|rect| scrollbar::scrollbar_grab_zone(rect).contains(pos))
        {
            return None;
        }
        let target = self.offset + usize::from(pos.y - self.area.y);
        let index = self
            .blocks
            .partition_point(|b| b.top <= target)
            .checked_sub(1)?;
        let block = &self.blocks[index];
        let Content::Work(i) = block.content else {
            return None;
        };
        (target < block.top + block.height()).then_some(i)
    }

    pub fn toggle_last(&mut self) {
        let Some(index) = self.blocks.len().checked_sub(1) else {
            return;
        };
        self.toggle(index);
    }

    fn toggle(&mut self, index: usize) {
        let block = &mut self.blocks[index];
        block.folded = !block.folded;
        block.dirty = true;
        self.invalidate(index);
    }

    pub fn click(&mut self, pos: Position, drag: bool) {
        if !self.area.contains(pos) {
            return;
        }
        let row = pos.y - self.area.y;
        let hit = self
            .track
            .filter(|track| scrollbar::scrollbar_grab_zone(*track).contains(pos));
        if hit.is_some() && self.total > usize::from(self.area.height) {
            match scrollbar::scrollbar_click_to_offset(
                row,
                self.area.height,
                self.total,
                self.area.height,
            ) {
                ScrollbarClickResult::Top => self.first(),
                ScrollbarClickResult::Bottom => self.latest(),
                ScrollbarClickResult::Offset(line) => self.scroll_to(line),
            }
        } else if !drag {
            let target = self.offset + usize::from(row);
            let Ok(index) = self.blocks.binary_search_by_key(&target, |block| block.top) else {
                return;
            };
            self.toggle(index);
        }
    }

    /// 在排版后的可见行中查找，越过末尾后从头继续。
    pub fn find(&mut self, matcher: &TextMatcher, reverse: bool) -> bool {
        let start = self.highlight;
        let mut first = None;
        let mut next = None;
        for block in &self.blocks {
            let lines = block.lines();
            for (relative, line) in lines.enumerate() {
                let line_no = block.top + relative;
                if !matcher.is_match(&line.to_string()) {
                    continue;
                }
                if reverse {
                    first = Some(line_no);
                    if start.is_none_or(|at| line_no < at) {
                        next = Some(line_no);
                    }
                } else {
                    first.get_or_insert(line_no);
                    if start.is_none_or(|at| line_no > at) {
                        next = Some(line_no);
                        break;
                    }
                }
            }
            if !reverse && next.is_some() {
                break;
            }
        }
        self.highlight = next.or(first);
        let Some(row) = self.highlight else {
            return false;
        };
        self.scroll_to(row.saturating_sub(usize::from(self.area.height) / 2));
        true
    }

    pub fn draw(&mut self, area: Rect, buf: &mut Buffer, opts: &Options) {
        self.area = area;
        if area.is_empty() {
            return;
        }
        let (inner, track) = scrollbar::split_area_for_scrollbar(area);
        self.track = track;
        let layout = HorizontalLayout::new(inner, &opts.layout);
        let content = layout.content;
        self.layout(usize::from(content.width), opts);
        self.offset = if self.follow {
            self.max_offset()
        } else {
            self.offset.min(self.max_offset())
        };

        let end = self.offset + usize::from(area.height);
        let start = self
            .blocks
            .partition_point(|block| block.top + block.height() <= self.offset);
        for block in &self.blocks[start..] {
            if block.top >= end {
                break;
            }
            let begin = self.offset.saturating_sub(block.top);
            let limit = (end - block.top).min(block.height());
            for row in begin..limit {
                let y = area.y + (block.top + row - self.offset) as u16;
                // 原版用户消息带浅色底纹，工具保留强调栏，命令正文使用深色终端背景。
                match &block.content {
                    Content::Tool(_) if layout.accent.width > 0 => {
                        buf.set_string(layout.accent.x, y, "▎", opts.theme.fg(block.accent));
                    }
                    Content::Text(message) if message.role == crate::protocol::Role::User => {
                        buf.set_style(
                            Rect::new(inner.x, y, inner.width, 1),
                            opts.theme.primary().bg(opts.theme.bg_light),
                        );
                    }
                    Content::Work(_) if row > 0 => {
                        buf.set_style(
                            Rect::new(content.x, y, content.width, 1),
                            opts.theme.primary().bg(opts.theme.bg_terminal),
                        );
                    }
                    _ => { /* 助手正文和通知沿用主背景。 */ }
                }
                let line = if block.body_only() {
                    &block.rows[row]
                } else if row == 0 {
                    &block.heading
                } else {
                    &block.rows[row - 1]
                };
                buf.set_line(content.x, y, line, content.width);
                if self.highlight == Some(block.top + row) {
                    buf.set_style(
                        Rect::new(content.x, y, content.width, 1),
                        opts.theme.selection_overlay(),
                    );
                }
            }
        }
        let theme = &opts.theme;
        scrollbar::render_scrollbar_styled(
            buf,
            track,
            self.total,
            area.height,
            self.offset,
            theme.primary().bg(theme.scrollbar_bg),
            theme.fg(theme.scrollbar_fg),
        );
    }
}
