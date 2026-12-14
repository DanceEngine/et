//! 管理终端前后缓冲区、超链接差异和内联视口。
// 本文件由 Aelita 从上游终端组件移植并修改，来源与许可见工作区 NOTICE。

// Derived from ratatui's Terminal implementation (MIT / Apache-2.0 dual license).
// Upstream: https://github.com/ratatui/ratatui — Copyright (c) The Ratatui Developers.
// Modified for inline viewport support. See ../NOTICE.
//
#![allow(clippy::collapsible_if)]

use ratatui::buffer::{CellDiffOption, CellWidth};
use std::io::{self, Write};
use std::sync::Arc;

use crossterm::{
    QueueableCommand as _,
    cursor::MoveTo,
    style::{Attribute, SetAttribute},
};
use ratatui::{
    CompletedFrame, TerminalOptions, Viewport,
    backend::{Backend, ClearType},
    buffer::{Buffer, Cell},
    layout::{Position, Rect, Size},
    style::{Color, Modifier},
};

/// A hyperlink region on a single screen row, in absolute viewport coordinates. Handed to [`Terminal::set_frame_links`]
/// each frame. The terminal folds these into a per-cell link layer that participates in the frame diff, so OSC 8
/// sequences are emitted (and cleared) by the same machinery that draws cells.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkSpan {
    pub row: u16,
    pub col_start: u16,
    pub col_end: u16,
    pub url: Arc<str>,
    /// Source grouping key (markdown / overlay id), not the emitted OSC 8 `id=`.
    pub id: Option<u32>,
}

/// Result of probing the terminal size (and cursor position for inline viewports) prior to
/// emitting any scrolling or clearing sequences. Produced by [`Terminal::probe_resize`] or
/// [`Terminal::probe_autoresize`] and consumed by [`Terminal::apply_resize`] or
/// [`Terminal::apply_resize_buffered`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PendingResize {
    area: Rect,
    viewport_area: Rect,
    lines_after_cursor: u16,
}

impl PendingResize {
    /// Viewport rectangle that will become active once this resize is applied.
    pub fn viewport_area(&self) -> Rect {
        self.viewport_area
    }
}

/// How the host terminal treats rows already on screen when its width shrinks.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum WidthShrink {
    /// Rows are cut at the new width and the cursor keeps its row.
    #[default]
    Truncates,
    /// Rows wider than the new width re-wrap onto extra rows. The cursor moves down with its cell.
    Rewraps,
}

/// Resolved hyperlink target stored in a frame's link table; `link_ids` entries
/// are 1-based indices into the matching `link_tables` vector.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct LinkRef {
    url: Arc<str>,
    /// Reminted OSC 8 `id=`, not [`LinkSpan::id`].
    id: Option<u32>,
}

struct LastNamedOsc8 {
    /// `None` groups consecutive unnamed same-URL wrap fragments.
    source_id: Option<u32>,
    url: Arc<str>,
    osc8_id: u32,
}

/// Resolve a per-cell link id (`0` = none) to its [`LinkRef`].
fn resolve_link<'a>(ids: &[u32], table: &'a [LinkRef], i: usize) -> Option<&'a LinkRef> {
    match ids.get(i).copied().unwrap_or(0) {
        0 => None,
        id => table.get((id - 1) as usize),
    }
}

/// Emit an OSC 8 hyperlink open sequence. Control characters are stripped from `url` to prevent premature sequence
/// termination or escape injection. ST would also be valid but is less widely supported.
fn write_osc8_open<W: Write>(w: &mut W, url: &str, id: Option<u32>) -> io::Result<()> {
    let sanitized: std::borrow::Cow<str> = if url.chars().any(|c| c.is_control()) {
        std::borrow::Cow::Owned(url.chars().filter(|c| !c.is_control()).collect())
    } else {
        std::borrow::Cow::Borrowed(url)
    };
    match id {
        Some(id) => write!(w, "\x1b]8;id={id};{sanitized}\x07"),
        None => write!(w, "\x1b]8;;{sanitized}\x07"),
    }
}

/// Emit an OSC 8 hyperlink close sequence.
fn write_osc8_close<W: Write>(w: &mut W) -> io::Result<()> {
    w.write_all(b"\x1b]8;;\x07")
}

/// Markdown ids restart per document; OSC 8 `id=` is terminal-global. Full-screen apps must set `id=` so wrap fragments
/// group as one hyperlink (Windows Terminal hover / Ctrl+click). Consecutive spans that share a source id and URL reuse
/// the reminted id; unnamed consecutive same-URL spans (soft-wrap of a scanned URL) do too.
fn next_osc8_id(
    span: &LinkSpan,
    last_named: &mut Option<LastNamedOsc8>,
    next: &mut u32,
) -> Option<u32> {
    match last_named.as_ref() {
        Some(last) if last.source_id == span.id && last.url == span.url => {
            return Some(last.osc8_id);
        }
        Some(_) | None => {
            // 新链接或第一段链接需要分配新的终端标识。
        }
    }
    *next = next.saturating_add(1);
    *last_named = Some(LastNamedOsc8 {
        source_id: span.id,
        url: Arc::clone(&span.url),
        osc8_id: *next,
    });
    Some(*next)
}

/// 显式借用当前帧。布局、画布和光标都由同一个终端实例提供。
pub struct Frame<'a> {
    pub area: Rect,
    pub buffer: &'a mut Buffer,
    pub cursor_position: Option<Position>,
    pub count: usize,
}

/// See the [`ratatui::backend`] module for more information. At the end of each draw pass, the two buffers are compared, and only
/// the changes between these buffers are written to the terminal, avoiding any redundant operations. After flushing these
/// changes, the buffers are swapped to prepare for the next draw cycle. Fixed viewports are not resized automatically.
#[derive(Debug, Default, Clone, Eq, PartialEq, Hash)]
pub struct Terminal<B>
where
    B: Backend<Error = io::Error>,
{
    /// The backend used to interface with the terminal
    backend: B,
    /// Holds the results of the current and previous draw calls. The two are compared at the end
    /// of each draw pass to output the necessary updates to the terminal
    buffers: [Buffer; 2],
    /// Index of the current buffer in the previous array
    current: usize,
    /// Whether the cursor is currently hidden
    hidden_cursor: bool,
    /// Viewport
    viewport: Viewport,
    /// Area of the viewport
    viewport_area: Rect,
    /// Last known area of the terminal. Used to detect if the internal buffers have to be resized.
    last_known_area: Rect,
    /// Last known position of the cursor. Used to find the new area when the viewport is inlined
    /// and the terminal resized.
    last_known_cursor_pos: Position,
    /// Decides where an inline resize finds the previous viewport top relative to the cursor.
    width_shrink: WidthShrink,
    /// Number of frames rendered up until current time.
    frame_count: usize,
    /// Per-cell hyperlink id layer (`0` = no link), one per entry in `buffers`
    /// and indexed identically (row-major over `viewport_area`). Populated by
    /// [`Terminal::set_frame_links`] and diffed in [`Terminal::flush_with_links`].
    link_ids: [Vec<u32>; 2],
    /// Per-frame hyperlink table; a `link_ids` value of `n` refers to entry
    /// `n - 1` of the matching table.
    link_tables: [Vec<LinkRef>; 2],
}

impl<B> Drop for Terminal<B>
where
    B: Backend<Error = io::Error>,
{
    fn drop(&mut self) {
        // Attempt to restore the cursor state
        if self.hidden_cursor {
            let Err(error) = self.show_cursor() else {
                return;
            };
            tracing::warn!(%error, "恢复光标失败");
        }
    }
}

fn front_back<T>(pair: &[T; 2], current: usize) -> (&T, &T) {
    let [a, b] = pair;
    if current == 0 { (a, b) } else { (b, a) }
}

fn front_back_mut<T>(pair: &mut [T; 2], current: usize) -> (&mut T, &mut T) {
    let [a, b] = pair;
    if current == 0 { (a, b) } else { (b, a) }
}

fn next_row_has_glyphs(rows: &[(String, bool, bool)], i: usize) -> bool {
    rows.get(i + 1).is_some_and(|(ansi, _, _)| !ansi.is_empty())
}

/// Xenl is pending only after a full-width wrap; a short joiner is a hard `\r\n`.
fn xenl_pending(rows: &[(String, bool, bool)], i: usize) -> bool {
    rows.get(i)
        .is_some_and(|(_, fills_width, wraps)| *wraps && *fills_width)
        && next_row_has_glyphs(rows, i)
}

/// The chunk's last row wraps onto `next` in the full list (chunk-local xenl cannot see it).
fn chunk_continues_xenl(
    chunk: &[(String, bool, bool)],
    next: Option<&(String, bool, bool)>,
) -> bool {
    chunk
        .last()
        .is_some_and(|(_, fills_width, wraps)| *wraps && *fills_width)
        && next.is_some_and(|(ansi, _, _)| !ansi.is_empty())
}

/// Do not end a mid-chunk on a xenl-pending wrap when `max_n` can absorb the
/// continuation. A wrap chain ≥ `max_n` still ends pending; [`write_semantic_rows`]
/// consumes xenl at the chunk end so the next CUP cannot insert a hard break.
/// Scroll-to-fill in [`Terminal::insert_before_rows_no_scrolling_regions`] must
/// still keep that consume off the last screen line.
fn mid_chunk_end(row_idx: usize, rows: &[(String, bool, bool)], max_n: usize) -> usize {
    if max_n == 0 || row_idx >= rows.len() {
        return row_idx;
    }
    let pending = |end: usize| end.checked_sub(1).is_some_and(|i| xenl_pending(rows, i));
    let mut end = row_idx.saturating_add(max_n).min(rows.len());
    while end > row_idx + 1 && end < rows.len() && pending(end) {
        end -= 1;
    }
    if end < rows.len() && pending(end) && end - row_idx < max_n {
        end += 1;
        while end < rows.len() && end - row_idx < max_n && pending(end) {
            end += 1;
        }
    }
    // max_n cannot absorb the continuation. One fewer painted row; scroll math
    // still has to reserve the consume line or fill pins it on last_screen.
    if end < rows.len() && pending(end) && end > row_idx + 1 && end - row_idx >= max_n {
        end -= 1;
    }
    end
}

impl<B> Terminal<B>
where
    B: Backend<Error = io::Error>,
{
    /// Creates a new [`Terminal`] with the given [`Backend`] with a full screen viewport.
    pub fn new(backend: B) -> io::Result<Self> {
        Self::with_options(
            backend,
            TerminalOptions {
                viewport: Viewport::Fullscreen,
            },
        )
    }

    /// Creates a new [`Terminal`] with the given [`Backend`] and [`TerminalOptions`].
    pub fn with_options(backend: B, options: TerminalOptions) -> io::Result<Self> {
        Self::with_options_inner(backend, options, None)
    }

    /// Creates a new [`Terminal`] with the given [`Backend`], [`TerminalOptions`], and a known
    /// starting cursor position, skipping `Backend::get_cursor_position` for [`Viewport::Inline`].
    pub fn with_options_with_cursor(
        backend: B,
        options: TerminalOptions,
        cursor_pos: Position,
    ) -> io::Result<Self> {
        Self::with_options_inner(backend, options, Some(cursor_pos))
    }

    fn with_options_inner(
        mut backend: B,
        options: TerminalOptions,
        known_cursor_pos: Option<Position>,
    ) -> io::Result<Self> {
        let area = match options.viewport {
            Viewport::Fullscreen | Viewport::Inline(_) => {
                Rect::from((Position::ORIGIN, backend.size()?))
            }
            Viewport::Fixed(area) => area,
        };
        let (viewport_area, cursor_pos) = match options.viewport {
            Viewport::Fullscreen => (area, Position::ORIGIN),
            Viewport::Inline(height) => match known_cursor_pos {
                Some(pos) => {
                    compute_inline_size_for_pos(&mut backend, pos, height, area.as_size(), 0)?
                }
                None => compute_inline_size(&mut backend, height, area.as_size(), 0)?,
            },
            Viewport::Fixed(area) => (area, area.as_position()),
        };
        let link_len = (viewport_area.width as usize) * (viewport_area.height as usize);
        Ok(Self {
            backend,
            buffers: [Buffer::empty(viewport_area), Buffer::empty(viewport_area)],
            current: 0,
            hidden_cursor: false,
            viewport: options.viewport,
            viewport_area,
            last_known_area: area,
            last_known_cursor_pos: cursor_pos,
            width_shrink: WidthShrink::default(),
            frame_count: 0,
            link_ids: [vec![0; link_len], vec![0; link_len]],
            link_tables: [Vec::new(), Vec::new()],
        })
    }

    /// Get a Frame object which provides a consistent view into the terminal state for rendering.
    pub fn get_frame(&mut self) -> Frame<'_> {
        let count = self.frame_count;
        Frame {
            cursor_position: None,
            area: self.viewport_area,
            buffer: self.current_buffer_mut(),
            count,
        }
    }

    /// Gets the current buffer as a mutable reference.
    pub fn current_buffer_mut(&mut self) -> &mut Buffer {
        front_back_mut(&mut self.buffers, self.current).0
    }

    pub const fn backend(&self) -> &B {
        &self.backend
    }

    /// Gets the backend as a mutable reference
    pub fn backend_mut(&mut self) -> &mut B {
        &mut self.backend
    }

    /// Ratatui 0.30 在差异迭代器中使用 usize 定位大视口，并处理字形的强制列宽。
    pub fn flush(&mut self) -> io::Result<bool> {
        let (current, previous) = front_back(&self.buffers, self.current);
        let mut last = None;
        let updates = previous.diff_iter(current).inspect(|&(x, y, _)| {
            last = Some(Position { x, y });
        });
        self.backend.draw(updates)?;
        match last {
            Some(position) => {
                self.last_known_cursor_pos = position;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// 使用绝对视口坐标重建本帧链接层，与上一帧比较后清除失效的链接。
    /// 每帧在绘制完成后、调用 [`Self::flush_with_links`] 前设置链接。传入空切片可清空本帧链接。
    pub fn set_frame_links(&mut self, spans: &[LinkSpan]) {
        let area = self.viewport_area;
        let width = area.width as usize;
        let len = width * (area.height as usize);

        let ids = front_back_mut(&mut self.link_ids, self.current).0;
        ids.clear();
        ids.resize(len, 0);
        let table = front_back_mut(&mut self.link_tables, self.current).0;
        table.clear();

        let mut next = 0u32;
        let mut last_named: Option<LastNamedOsc8> = None;

        for span in spans {
            if span.row < area.y || span.row >= area.bottom() {
                continue;
            }
            let start = span.col_start.max(area.x);
            let end = span.col_end.min(area.right());
            if start >= end {
                continue;
            }
            let osc8_id = next_osc8_id(span, &mut last_named, &mut next);
            let id = (table.len() + 1) as u32;
            table.push(LinkRef {
                url: Arc::clone(&span.url),
                id: osc8_id,
            });
            let row = (span.row - area.y) as usize;
            let row_origin = row * width;
            let first = row_origin + usize::from(start - area.x);
            let limit = row_origin + usize::from(end - area.x);
            let Some(cells) = ids.get_mut(first..limit) else {
                continue;
            };
            cells.fill(id);
        }
    }

    /// Like [`flush`](Self::flush) but emits OSC 8 hyperlinks for cells covered by the current link layer (see
    /// [`set_frame_links`](Self::set_frame_links)). A cell is rewritten when its content/style changed or its link changed,
    /// so links are cleared automatically when they disappear — no out-of-band repaint.
    pub fn flush_with_links(&mut self) -> io::Result<bool>
    where
        B: Write,
    {
        let cur = self.current;

        // Fast path: no hyperlinks in either the current or previous frame. The link layer can't affect the diff or emission, so
        // fall back to the plain cell diff + draw — byte-for-byte identical to `flush` with zero per-cell link resolution. This
        // keeps the overwhelmingly common link-free frame (streaming output, etc.) as cheap as before.
        let no_links = {
            let (cur_tables, prev_tables) = front_back(&self.link_tables, cur);
            cur_tables.is_empty() && prev_tables.is_empty()
        };
        if no_links {
            return self.flush();
        }

        let (cur_buf, prev_buf) = front_back(&self.buffers, cur);
        let (cur_ids, prev_ids) = front_back(&self.link_ids, cur);
        let (cur_tables, prev_tables) = front_back(&self.link_tables, cur);
        let updates = diff_large_with_links(
            prev_buf,
            cur_buf,
            prev_ids,
            cur_ids,
            prev_tables,
            cur_tables,
        );
        let Some(&(x, y, _)) = updates.last() else {
            return Ok(false);
        };
        self.last_known_cursor_pos = Position { x, y };
        let area = cur_buf.area;
        emit_frame_with_links(&mut self.backend, &updates, cur_ids, cur_tables, area)?;
        Ok(true)
    }

    /// Like [`flush_with_links`](Self::flush_with_links), but queues an SGR reset and move to the
    /// viewport origin and unconditionally emits every non-skipped cell in the current buffer
    /// (including default blanks). Used by in-place full repaints to overwrite cleared or dirty
    /// terminal cells—even on transparent themes—without emitting an erase-display escape.
    pub fn flush_all_with_links(&mut self) -> io::Result<bool>
    where
        B: Write,
    {
        let cur = self.current;
        let area = front_back(&self.buffers, cur).0.area;
        self.backend.queue(SetAttribute(Attribute::Reset))?;
        self.backend.queue(MoveTo(area.x, area.y))?;

        let (cur_buf, _) = front_back(&self.buffers, cur);
        let (cur_ids, _) = front_back(&self.link_ids, cur);
        let (cur_tables, _) = front_back(&self.link_tables, cur);
        let updates = all_cells_large(cur_buf);
        let Some(&(x, y, _)) = updates.last() else {
            return Ok(false);
        };
        self.last_known_cursor_pos = Position { x, y };
        if cur_tables.is_empty() {
            self.backend.draw(updates.into_iter())?;
        } else {
            emit_frame_with_links(&mut self.backend, &updates, cur_ids, cur_tables, area)?;
        }
        Ok(true)
    }

    /// Compute the resize target for `area` without mutating terminal output. For inline viewports
    /// this still issues the backend's cursor-position query, so callers using DEC 2026
    /// synchronized output must invoke it *before* emitting `BeginSynchronizedUpdate`.
    pub fn probe_resize(&mut self, area: Rect) -> io::Result<PendingResize> {
        let (viewport_area, lines_after_cursor) = match self.viewport {
            // This is how the viewport is used when the alternate screen is unavailable (e.g. under Zellij or tmux control mode, or
            // with `--no-alt-screen`): the whole terminal is one inline viewport standing in for a fullscreen app. On resize it must
            // keep spanning the entire terminal, exactly like a fullscreen viewport. Filling the new area avoids both.
            Viewport::Inline(_)
                if self.viewport_area.y == 0
                    && self.viewport_area.height >= self.last_known_area.height =>
            {
                (area, 0)
            }
            Viewport::Inline(_) => {
                let offset_in_previous_viewport = self.reflowed_cursor_offset(area.width);
                // The stored `Inline` height lags `set_viewport_area`. A stale taller height makes the new area cover committed rows
                let (next_area, _pos, lines_after_cursor) = plan_inline_size(
                    &mut self.backend,
                    self.viewport_area.height,
                    area.as_size(),
                    offset_in_previous_viewport,
                )?;
                (next_area, lines_after_cursor)
            }
            Viewport::Fixed(_) | Viewport::Fullscreen => (area, 0),
        };
        Ok(PendingResize {
            area,
            viewport_area,
            lines_after_cursor,
        })
    }

    /// Queries the backend for size (and inline cursor position when needed) without emitting
    /// terminal mutations. Returns `Some` when the reported area differs from `last_known_area`.
    pub fn probe_autoresize(&mut self) -> io::Result<Option<PendingResize>> {
        // fixed viewports do not get autoresized
        match self.viewport {
            Viewport::Fixed(_) => Ok(None),
            Viewport::Inline(_) | Viewport::Fullscreen => {
                let area = Rect::from((Position::ORIGIN, self.size()?));
                if area == self.last_known_area {
                    return Ok(None);
                }
                self.probe_resize(area).map(Some)
            }
        }
    }

    /// Applies a resize plan returned by [`Self::probe_resize`] or [`Self::probe_autoresize`].
    pub fn apply_resize(&mut self, pending: PendingResize) -> io::Result<()> {
        if pending.lines_after_cursor > 0 {
            self.backend.append_lines(pending.lines_after_cursor)?;
        }
        self.finish_apply_resize(pending)
    }

    /// Applies a resize plan while queueing `"\r\n"` bytes directly onto `self.backend` instead of
    /// calling `Backend::append_lines`, avoiding a premature flush inside a synchronized update.
    pub fn apply_resize_buffered(&mut self, pending: PendingResize) -> io::Result<()>
    where
        B: Write,
    {
        for _ in 0..pending.lines_after_cursor {
            self.backend.write_all(b"\r\n")?;
        }
        self.finish_apply_resize(pending)
    }

    fn finish_apply_resize(&mut self, pending: PendingResize) -> io::Result<()> {
        self.set_viewport_area(pending.viewport_area);
        self.clear()?;

        self.last_known_area = pending.area;
        Ok(())
    }

    /// Updates the Terminal so that internal buffers match the requested area. Requested area will be saved to remain
    /// consistent when rendering. This leads to a full clear of the screen.
    pub fn resize(&mut self, area: Rect) -> io::Result<()> {
        let pending = self.probe_resize(area)?;
        self.apply_resize(pending)
    }

    /// Queries the backend for size and resizes if it doesn't match the previous size.
    pub fn autoresize(&mut self) -> io::Result<()> {
        match self.probe_autoresize()? {
            Some(pending) => self.apply_resize(pending),
            None => Ok(()),
        }
    }

    /// Returns a [`CompletedFrame`] if successful, otherwise a [`std::io::Error`]. This method will: This is because each
    /// frame is compared to the previous frame to determine what has changed, and only the changes are written to the
    /// terminal. If the render callback does not fully render the frame, the terminal will not be in a consistent state.
    pub fn draw<F>(&mut self, render_callback: F) -> io::Result<CompletedFrame<'_>>
    where
        F: FnOnce(&mut Frame),
    {
        self.try_draw(|frame| {
            render_callback(frame);
            io::Result::Ok(())
        })
    }

    /// Tries to draw a single frame to the terminal. Returns [`Result::Ok`] containing a [`CompletedFrame`] if successful,
    /// otherwise [`Result::Err`] containing the [`std::io::Error`] that caused the failure. This is because each frame is
    /// compared to the previous frame to determine what has changed, and only the changes are written to the terminal.
    pub fn try_draw<F, E>(&mut self, render_callback: F) -> io::Result<CompletedFrame<'_>>
    where
        F: FnOnce(&mut Frame) -> Result<(), E>,
        E: Into<io::Error>,
    {
        // Autoresize - otherwise we get glitches if shrinking or potential desync between widgets
        // and the terminal (if growing), which may OOB.
        self.autoresize()?;

        let mut frame = self.get_frame();

        render_callback(&mut frame).map_err(Into::into)?;

        // We can't change the cursor position right away because we have to flush the frame to
        // stdout first. But we also can't keep the frame around, since it holds a &mut to
        // Buffer. Thus, we're taking the important data out of the Frame and dropping it.
        let cursor_position = frame.cursor_position;

        // Draw to stdout
        self.flush()?;

        match cursor_position {
            None => self.hide_cursor()?,
            Some(position) => {
                self.show_cursor()?;
                self.set_cursor_position(position)?;
            }
        }

        self.swap_buffers();

        // Flush
        self.backend.flush()?;

        let completed_frame = CompletedFrame {
            buffer: front_back(&self.buffers, self.current).1,
            area: self.last_known_area,
            count: self.frame_count,
        };

        // increment frame count before returning from draw
        self.frame_count = self.frame_count.wrapping_add(1);

        Ok(completed_frame)
    }

    /// Hides the cursor.
    pub fn hide_cursor(&mut self) -> io::Result<()> {
        self.backend.hide_cursor()?;
        self.hidden_cursor = true;
        Ok(())
    }

    /// Shows the cursor.
    pub fn show_cursor(&mut self) -> io::Result<()> {
        self.backend.show_cursor()?;
        self.hidden_cursor = false;
        Ok(())
    }

    /// This is the position of the cursor after the last draw call and is returned as a tuple of `(x, y)` coordinates.
    #[deprecated = "the method get_cursor_position indicates more clearly what about the cursor to get"]
    pub fn get_cursor(&mut self) -> io::Result<(u16, u16)> {
        let Position { x, y } = self.get_cursor_position()?;
        Ok((x, y))
    }

    /// Sets the cursor position.
    #[deprecated = "the method set_cursor_position indicates more clearly what about the cursor to set"]
    pub fn set_cursor(&mut self, x: u16, y: u16) -> io::Result<()> {
        self.set_cursor_position(Position { x, y })
    }

    /// Gets the current cursor position.
    ///
    /// This is the position of the cursor after the last draw call.
    pub fn get_cursor_position(&mut self) -> io::Result<Position> {
        self.backend.get_cursor_position()
    }

    /// Sets the cursor position.
    pub fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> io::Result<()> {
        let position = position.into();
        self.backend.set_cursor_position(position)?;
        self.last_known_cursor_pos = position;
        Ok(())
    }

    /// Clear the terminal and force a full redraw on the next draw call.
    pub fn clear(&mut self) -> io::Result<()> {
        match self.viewport {
            Viewport::Fullscreen => self.backend.clear_region(ClearType::All)?,
            Viewport::Inline(_) => {
                self.backend
                    .set_cursor_position(self.viewport_area.as_position())?;
                self.backend.clear_region(ClearType::AfterCursor)?;
            }
            Viewport::Fixed(_) => {
                let area = self.viewport_area;
                for y in area.top()..area.bottom() {
                    self.backend.set_cursor_position(Position { x: 0, y })?;
                    self.backend.clear_region(ClearType::AfterCursor)?;
                }
            }
        }
        // Reset the back buffer to make sure the next update will redraw everything.
        front_back_mut(&mut self.buffers, self.current).1.reset();
        self.reset_back_links();
        Ok(())
    }

    /// Reset the inactive (back) hyperlink layer in lockstep with the back cell
    /// buffer, so a stale link can never survive a buffer reset.
    fn reset_back_links(&mut self) {
        for id in front_back_mut(&mut self.link_ids, self.current)
            .1
            .iter_mut()
        {
            *id = 0;
        }
        front_back_mut(&mut self.link_tables, self.current)
            .1
            .clear();
    }

    /// Resets the back buffer without clearing the screen
    /// This is useful when you want to queue clear commands yourself
    pub fn reset_back_buffer(&mut self) {
        front_back_mut(&mut self.buffers, self.current).1.reset();
        self.reset_back_links();
    }

    /// Clears the inactive buffer and swaps it with the current buffer
    pub fn swap_buffers(&mut self) {
        front_back_mut(&mut self.buffers, self.current).1.reset();
        self.reset_back_links();
        self.current = 1 - self.current;
    }

    /// Queries the real size of the backend.
    pub fn size(&self) -> io::Result<Size> {
        self.backend.size()
    }

    /// Insert some content before the current inline viewport. This has no effect when the viewport is not inline. The
    /// content of that `Buffer` will then be inserted before the viewport. If the viewport isn't yet at the bottom of the
    /// screen, inserted lines will push it towards the bottom. Insert a single line before the current viewport
    pub fn insert_before<F>(&mut self, height: u16, draw_fn: F) -> io::Result<()>
    where
        F: FnOnce(&mut Buffer),
    {
        match self.viewport {
            #[cfg(feature = "scrolling-regions")]
            Viewport::Inline(_) => self.insert_before_scrolling_regions(height, draw_fn),
            #[cfg(not(feature = "scrolling-regions"))]
            Viewport::Inline(_) => self.insert_before_no_scrolling_regions(height, draw_fn),
            Viewport::Fullscreen | Viewport::Fixed(_) => Ok(()),
        }
    }

    /// Insert wrap-aware ANSI rows before the inline viewport.
    ///
    /// Mid-insert wrap rows omit `\r\n` so the terminal sets `WRAPLINE`.
    /// A full-width hard break (fills, does not wrap) disables autowrap so xenl cannot join the next line.
    pub fn insert_before_rows(&mut self, rows: &[(String, bool, bool)]) -> io::Result<()>
    where
        B: Write,
    {
        match self.viewport {
            Viewport::Inline(_) => {
                let height = u16::try_from(rows.len()).map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "insert_before_rows: row count exceeds u16",
                    )
                })?;
                if height == 0 {
                    return Ok(());
                }
                self.insert_before_rows_no_scrolling_regions(rows, height)
            }
            Viewport::Fullscreen | Viewport::Fixed(_) => Ok(()),
        }
    }

    /// Sets the height of an inline viewport and resizes it accordingly. This method only works with inline viewports. For
    /// other viewport types, it has no effect. The viewport will be resized to the new height, and the buffers will be
    /// cleared and reallocated to match the new size.
    pub fn set_viewport_height(&mut self, new_height: u16) -> io::Result<()> {
        let Viewport::Inline(height) = &mut self.viewport else {
            return Ok(());
        };
        // Comparing against a stale stored height made a genuine grow read as a shrink, skipping the grow-time `scroll_up` below
        // — so the viewport's top never moved up and the taller region ran off the bottom of the screen (an opened dropdown's
        // items landed off-screen).
        let old_height = self.viewport_area.height;
        *height = new_height;
        if old_height == new_height {
            return Ok(());
        }

        self.clear()?;

        let new_y = match new_height.cmp(&old_height) {
            std::cmp::Ordering::Greater => {
                let overflow = new_height.saturating_sub(
                    self.last_known_area
                        .height
                        .saturating_sub(self.viewport_area.y),
                );
                if overflow > 0 {
                    // 先把即将被视口覆盖的行推到终端历史区，再上移视口。
                    self.scroll_up(overflow)?;
                    self.viewport_area.y.saturating_sub(overflow)
                } else {
                    self.viewport_area.y
                }
            }
            std::cmp::Ordering::Less | std::cmp::Ordering::Equal => self.viewport_area.y,
        };

        self.set_viewport_area(Rect {
            height: new_height,
            y: new_y,
            ..self.viewport_area
        });
        self.clear()
    }

    /// Implement `Self::insert_before` using standard backend capabilities.
    #[cfg(not(feature = "scrolling-regions"))]
    fn insert_before_no_scrolling_regions(
        &mut self,
        height: u16,
        draw_fn: impl FnOnce(&mut Buffer),
    ) -> io::Result<()> {
        // The approach of this function is to first render all of the lines to insert into a
        // temporary buffer, and then to loop drawing chunks from the buffer to the screen. drawing
        // this buffer onto the screen.
        let area = Rect {
            x: 0,
            y: 0,
            width: self.viewport_area.width,
            height,
        };
        let mut buffer = Buffer::empty(area);
        draw_fn(&mut buffer);
        let mut buffer = buffer.content.as_slice();

        // Use i32 variables so we don't have worry about overflowed u16s when adding, or about
        // negative results when subtracting.
        let mut drawn_height: i32 = self.viewport_area.top().into();
        let mut buffer_height: i32 = height.into();
        let viewport_height: i32 = self.viewport_area.height.into();
        let screen_height: i32 = self.last_known_area.height.into();

        // The algorithm here is to loop, drawing large chunks of text (up to a screen-full at a time), until the remainder of
        // the buffer plus the viewport fits on the screen. We choose this loop condition because it guarantees that we can write
        // the remainder of the buffer with just one call to Self::draw_lines().
        while buffer_height + viewport_height > screen_height {
            // We choose the minimal possible scroll amount so we don't end up with the viewport sitting in the middle of the screen
            // when this function is done. We want `scroll_up` to be enough so that, after drawing, we have used the whole screen
            // (drawn_height - scroll_up + to_draw = screen_height). In this case, we just don't scroll at all.
            let to_draw = buffer_height.min(screen_height);
            let scroll_up = 0.max(drawn_height + to_draw - screen_height);
            self.scroll_up(scroll_up as u16)?;
            buffer = self.draw_lines((drawn_height - scroll_up) as u16, to_draw as u16, buffer)?;
            drawn_height += to_draw - scroll_up;
            buffer_height -= to_draw;
        }

        // There is now enough room on the screen for the remaining buffer plus the viewport, though we may still need to scroll
        // up some of the existing text first. However, it's possible that the viewport didn't start on the bottom of the screen
        // and the added lines weren't enough to push it all the way to the bottom.
        let scroll_up = 0.max(drawn_height + buffer_height + viewport_height - screen_height);
        self.scroll_up(scroll_up as u16)?;
        self.draw_lines(
            (drawn_height - scroll_up) as u16,
            buffer_height as u16,
            buffer,
        )?;
        drawn_height += buffer_height - scroll_up;

        self.set_viewport_area(Rect {
            y: drawn_height as u16,
            ..self.viewport_area
        });

        // We didn't clear earlier for two reasons. First, it wasn't necessary because the buffer we drew out of isn't sparse, so
        // it overwrote whatever was on the screen. Second, there is a weird bug with tmux where a full screen clear plus
        // immediate scrolling causes some garbage to go into the scrollback.
        self.clear()?;

        Ok(())
    }

    /// Same scroll math as [`Self::insert_before_no_scrolling_regions`], with one row of slack so a streaming chunk cannot autowrap off the last screen line. Xenl consume at a mid-chunk end needs a second slack row: fill math would otherwise pin the pending wrap on `last_screen`.
    fn insert_before_rows_no_scrolling_regions(
        &mut self,
        rows: &[(String, bool, bool)],
        height: u16,
    ) -> io::Result<()>
    where
        B: Write,
    {
        let mut drawn_height: i32 = self.viewport_area.top().into();
        let mut remaining: i32 = i32::from(height);
        let viewport_height: i32 = self.viewport_area.height.into();
        let screen_height: i32 = self.last_known_area.height.into();
        let max_chunk = if screen_height > 1 {
            screen_height - 1
        } else {
            screen_height
        };
        let mut row_idx = 0usize;
        let max_n = usize::try_from(max_chunk).unwrap_or(0);

        while remaining + viewport_height > screen_height {
            let end = mid_chunk_end(row_idx, rows, max_n);
            let n = end.saturating_sub(row_idx);
            if n == 0 {
                break;
            }
            let to_draw = i32::try_from(n).unwrap_or(0);
            let chunk = rows.get(row_idx..end).unwrap_or(&[]);
            let more_xenl = chunk_continues_xenl(chunk, rows.get(end));
            // Fill would pin the last painted row on last_screen. Xenl consume
            // wrapping from there extra-scrolls and native-copy-joins the dummy.
            let consume_slack = if more_xenl && screen_height > 1 { 1 } else { 0 };
            let scroll_up = 0.max(drawn_height + to_draw + consume_slack - screen_height);
            self.scroll_up(scroll_up as u16)?;
            let y = (drawn_height - scroll_up) as u16;
            self.write_semantic_rows(y, chunk, more_xenl)?;
            row_idx = end;
            drawn_height += to_draw - scroll_up;
            remaining -= to_draw;
        }

        let scroll_up = 0.max(drawn_height + remaining + viewport_height - screen_height);
        self.scroll_up(scroll_up as u16)?;
        let y = (drawn_height - scroll_up) as u16;
        let chunk = rows.get(row_idx..).unwrap_or(&[]);
        self.write_semantic_rows(y, chunk, false)?;
        drawn_height += remaining - scroll_up;

        self.set_viewport_area(Rect {
            y: drawn_height as u16,
            ..self.viewport_area
        });
        self.clear()?;
        Ok(())
    }

    /// CUP once at the chunk start. Xenl-continue only on a full-width wrap onto a nonempty next row;
    /// a short joiner hard-breaks, and a full-width hard break is DECAWM-off after any xenl consume.
    /// `more_xenl` is the wrap-pending state of this chunk's last row in the full row list.
    fn write_semantic_rows(
        &mut self,
        y_offset: u16,
        rows: &[(String, bool, bool)],
        more_xenl: bool,
    ) -> io::Result<()>
    where
        B: Write,
    {
        if rows.is_empty() {
            return Ok(());
        }
        let last_screen = self.last_known_area.height.saturating_sub(1);
        self.set_cursor_position(Position::new(0, y_offset))?;
        let mut consume_xenl = false;
        for (i, (ansi, fills_width, _)) in rows.iter().enumerate() {
            let y = y_offset.saturating_add(u16::try_from(i).unwrap_or(u16::MAX));
            let continues = xenl_pending(rows, i) || (more_xenl && i + 1 == rows.len());
            let disable_autowrap = *fills_width && !continues;
            if consume_xenl {
                // Dummy printable first: CSI ?7l drops wrap-pending on VTE/xterm without WRAPLINE.
                self.backend.write_all(b" \r")?;
            }
            if disable_autowrap {
                self.backend.write_all(b"\x1b[?7l")?;
            }
            self.backend.write_all(ansi.as_bytes())?;
            if !continues {
                // Short/empty rows do not overwrite the rest of a longer live line.
                if !*fills_width {
                    self.backend.write_all(b"\x1b[K")?;
                }
                if y < last_screen {
                    self.backend.write_all(b"\r\n")?;
                }
            }
            if disable_autowrap {
                self.backend.write_all(b"\x1b[?7h")?;
            }
            consume_xenl = continues;
        }
        if consume_xenl {
            // Latch WRAPLINE before the next chunk CUPs; a wrap chain ≥ screen_height-1
            // cannot keep the continuation in this chunk.
            self.backend.write_all(b" \r")?;
        }
        Backend::flush(&mut self.backend)
    }

    /// If a terminal supports scrolling regions, it means that we can define a subset of rows of the screen, and then tell
    /// the terminal to scroll up or down just within that region. The rows outside of the region are not affected. This
    /// function utilizes this feature to avoid having to redraw the viewport.
    #[cfg(feature = "scrolling-regions")]
    fn insert_before_scrolling_regions(
        &mut self,
        mut height: u16,
        draw_fn: impl FnOnce(&mut Buffer),
    ) -> io::Result<()> {
        // The approach of this function is to first render all of the lines to insert into a
        // temporary buffer, and then to loop drawing chunks from the buffer to the screen. drawing
        // this buffer onto the screen.
        let area = Rect {
            x: 0,
            y: 0,
            width: self.viewport_area.width,
            height,
        };
        let mut buffer = Buffer::empty(area);
        draw_fn(&mut buffer);
        let mut buffer = buffer.content.as_slice();

        // Handle the special case where the viewport takes up the whole screen.
        if self.viewport_area.height == self.last_known_area.height {
            // "Borrow" the top line of the viewport. Draw over it, then immediately scroll it into
            // scrollback. Do this repeatedly until the whole buffer has been put into scrollback.
            let mut first = true;
            while !buffer.is_empty() {
                buffer = if first {
                    self.draw_lines(0, 1, buffer)?
                } else {
                    self.draw_lines_over_cleared(0, 1, buffer)?
                };
                first = false;
                self.backend.scroll_region_up(0..1, 1)?;
            }

            // Redraw the top line of the viewport.
            let width = self.viewport_area.width as usize;
            let back = front_back(&self.buffers, self.current).1;
            let top_line = back
                .content
                .get(..width)
                .unwrap_or(back.content.as_slice())
                .to_vec();
            self.draw_lines_over_cleared(0, 1, &top_line)?;
            return Ok(());
        }

        // Handle the case where the viewport isn't yet at the bottom of the screen.
        {
            let viewport_top = self.viewport_area.top();
            let viewport_bottom = self.viewport_area.bottom();
            let screen_bottom = self.last_known_area.bottom();
            if viewport_bottom < screen_bottom {
                let to_draw = height.min(screen_bottom - viewport_bottom);
                self.backend
                    .scroll_region_down(viewport_top..viewport_bottom + to_draw, to_draw)?;
                buffer = self.draw_lines_over_cleared(viewport_top, to_draw, buffer)?;
                self.set_viewport_area(Rect {
                    y: viewport_top + to_draw,
                    ..self.viewport_area
                });
                height -= to_draw;
            }
        }

        let viewport_top = self.viewport_area.top();
        while height > 0 {
            let to_draw = height.min(viewport_top);
            self.backend.scroll_region_up(0..viewport_top, to_draw)?;
            buffer = self.draw_lines_over_cleared(viewport_top - to_draw, to_draw, buffer)?;
            height -= to_draw;
        }

        Ok(())
    }

    /// Draw lines at the given vertical offset. The slice of cells must contain enough cells
    /// for the requested lines. A slice of the unused cells are returned.
    fn draw_lines<'a>(
        &mut self,
        y_offset: u16,
        lines_to_draw: u16,
        cells: &'a [Cell],
    ) -> io::Result<&'a [Cell]> {
        let width: usize = self.last_known_area.width.into();
        let (to_draw, remainder) = cells.split_at(width * lines_to_draw as usize);
        if lines_to_draw > 0 {
            let iter = to_draw
                .iter()
                .enumerate()
                .filter(|(_, c)| c.diff_option != CellDiffOption::Skip)
                .map(|(i, c)| ((i % width) as u16, y_offset + (i / width) as u16, c));
            self.backend.draw(iter)?;
            Backend::flush(&mut self.backend)?;
        }
        Ok(remainder)
    }

    /// Draw lines at the given vertical offset, assuming that the lines they are replacing on the
    /// screen are cleared. The slice of cells must contain enough cells for the requested lines. A
    /// slice of the unused cells are returned.
    #[cfg(feature = "scrolling-regions")]
    fn draw_lines_over_cleared<'a>(
        &mut self,
        y_offset: u16,
        lines_to_draw: u16,
        cells: &'a [Cell],
    ) -> io::Result<&'a [Cell]> {
        let width: usize = self.last_known_area.width.into();
        let (to_draw, remainder) = cells.split_at(width * lines_to_draw as usize);
        if lines_to_draw > 0 {
            let area = Rect::new(0, y_offset, width as u16, lines_to_draw);
            let old = Buffer::empty(area);
            let new = Buffer {
                area,
                content: to_draw.to_vec(),
            };
            self.backend.draw(old.diff(&new).into_iter())?;
            self.backend.flush()?;
        }
        Ok(remainder)
    }

    /// Scroll the whole screen up by the given number of lines.
    fn scroll_up(&mut self, lines_to_scroll: u16) -> io::Result<()> {
        if lines_to_scroll > 0 {
            self.set_cursor_position(Position::new(
                0,
                self.last_known_area.height.saturating_sub(1),
            ))?;
            self.backend.append_lines(lines_to_scroll)?;
        }
        Ok(())
    }
}

/// 整帧刷新时跳过宽字形占用的后续列。
fn all_cells_large(buf: &Buffer) -> Vec<(u16, u16, &Cell)> {
    let area = buf.area;
    let width = area.width as usize;
    if width == 0 {
        return Vec::new();
    }

    let mut updates: Vec<(u16, u16, &Cell)> = Vec::with_capacity(buf.content.len());
    let mut to_skip: usize = 0;

    for (i, current) in buf.content.iter().enumerate() {
        if i % width == 0 {
            to_skip = 0;
        }
        if to_skip > 0 {
            to_skip -= 1;
        } else if current.diff_option != CellDiffOption::Skip {
            let x = area.x + (i % width) as u16;
            let y = area.y + (i / width) as u16;
            updates.push((x, y, current));
            to_skip = usize::from(current.cell_width().saturating_sub(1));
        }
    }
    updates
}

/// 同一字形的链接发生变化时也要重绘，确保旧的 OSC 8 链接被清除。
fn diff_large_with_links<'a>(
    prev: &Buffer,
    next: &'a Buffer,
    prev_ids: &[u32],
    next_ids: &[u32],
    prev_table: &[LinkRef],
    next_table: &[LinkRef],
) -> Vec<(u16, u16, &'a Cell)> {
    let previous_buffer = &prev.content;
    let next_buffer = &next.content;

    let area = prev.area;
    let width = area.width as usize;

    let mut updates: Vec<(u16, u16, &Cell)> = Vec::new();
    let mut invalidated: usize = 0;
    let mut to_skip: usize = 0;

    for (i, (current, previous)) in next_buffer.iter().zip(previous_buffer.iter()).enumerate() {
        let link_changed =
            resolve_link(next_ids, next_table, i) != resolve_link(prev_ids, prev_table, i);
        if current.diff_option != CellDiffOption::Skip
            && (current.diff_option == CellDiffOption::AlwaysUpdate
                || current != previous
                || link_changed
                || invalidated > 0)
            && to_skip == 0
        {
            let x = area.x + (i % width) as u16;
            let y = area.y + (i / width) as u16;
            updates.push((x, y, current));
        }

        let current_width = usize::from(current.cell_width());
        to_skip = if to_skip == 0 {
            current_width.saturating_sub(1)
        } else {
            to_skip - 1
        };
        let affected_width = current_width.max(usize::from(previous.cell_width()));
        invalidated = std::cmp::max(affected_width, invalidated).saturating_sub(1);
    }
    updates
}

/// Emit a frame's cell updates with OSC 8 hyperlinks. Keeping a link open across `draw`'s internal cursor moves is
/// correct because OSC 8 is a sticky terminal mode — only the written cells inherit it, and unchanged cells in any gap
/// keep whatever link they already had.
fn emit_frame_with_links<B: Backend<Error = io::Error> + Write>(
    backend: &mut B,
    updates: &[(u16, u16, &Cell)],
    cur_ids: &[u32],
    cur_table: &[LinkRef],
    area: Rect,
) -> io::Result<()> {
    let width = area.width as usize;
    let resolve = |x: u16, y: u16| -> Option<&LinkRef> {
        let idx = (y - area.y) as usize * width + (x - area.x) as usize;
        resolve_link(cur_ids, cur_table, idx)
    };

    let mut i = 0;
    while i < updates.len() {
        // Invariant: `i < updates.len()` (loop guard) and below `i < j <= updates.len()`, so `updates[i]` and the slice
        // `updates[i..j]` never panic. `resolve` indexes via `cur_ids.get(..)` (bounds-safe) and the coordinates come from
        // `diff_large_with_links` as `area.{x,y} +..`, so `(y - area.y)` / `(x - area.x)` cannot underflow.
        let Some(&(x, y, _)) = updates.get(i) else {
            break;
        };
        let link = resolve(x, y);

        // Extend the run while the resolved link is identical.
        let mut j = i + 1;
        while j < updates.len() {
            let Some(&(nx, ny, _)) = updates.get(j) else {
                break;
            };
            if resolve(nx, ny) != link {
                break;
            }
            j += 1;
        }

        let Some(run) = updates.get(i..j) else { break };
        match link {
            Some(link) => {
                write_osc8_open(backend, &link.url, link.id)?;
                // Always close the hyperlink, even if the cell draw errors, so a
                // dangling OSC 8 open can never be flushed to the terminal.
                let drawn = backend.draw(run.iter().copied());
                write_osc8_close(backend)?;
                drawn?;
            }
            None => {
                backend.draw(run.iter().copied())?;
            }
        }

        i = j;
    }
    Ok(())
}

/// Columns of row `y` a reflowing terminal keeps when re-wrapping. They run through the last glyph or visibly styled blank.
fn row_extent(buf: &Buffer, y: u16) -> u16 {
    let area = buf.area;
    (area.left()..area.right())
        .rev()
        .find_map(|x| {
            let cell = buf.cell((x, y))?;
            let is_blank = cell.symbol().trim().is_empty()
                && cell.bg == Color::Reset
                && !cell
                    .modifier
                    .intersects(Modifier::REVERSED | Modifier::UNDERLINED);
            let width = cell.cell_width().max(1);
            (!is_blank).then(|| (x - area.left()).saturating_add(width))
        })
        .unwrap_or(0)
}

fn plan_inline_size_for_pos(
    pos: Position,
    height: u16,
    size: Size,
    offset_in_previous_viewport: u16,
) -> (Rect, Position, u16) {
    let mut row = pos.y;

    let max_height = size.height.min(height);

    let lines_after_cursor = height
        .saturating_sub(offset_in_previous_viewport)
        .saturating_sub(1);

    let available_lines = size.height.saturating_sub(row).saturating_sub(1);
    let missing_lines = lines_after_cursor.saturating_sub(available_lines);
    if missing_lines > 0 {
        row = row.saturating_sub(missing_lines);
    }
    row = row.saturating_sub(offset_in_previous_viewport);

    (
        Rect {
            x: 0,
            y: row,
            width: size.width,
            height: max_height,
        },
        pos,
        lines_after_cursor,
    )
}

fn plan_inline_size<B: Backend<Error = io::Error>>(
    backend: &mut B,
    height: u16,
    size: Size,
    offset_in_previous_viewport: u16,
) -> io::Result<(Rect, Position, u16)> {
    let pos = backend.get_cursor_position()?;
    Ok(plan_inline_size_for_pos(
        pos,
        height,
        size,
        offset_in_previous_viewport,
    ))
}

fn compute_inline_size_for_pos<B: Backend<Error = io::Error>>(
    backend: &mut B,
    pos: Position,
    height: u16,
    size: Size,
    offset_in_previous_viewport: u16,
) -> io::Result<(Rect, Position)> {
    let (viewport_area, pos, lines_after_cursor) =
        plan_inline_size_for_pos(pos, height, size, offset_in_previous_viewport);
    backend.append_lines(lines_after_cursor)?;
    Ok((viewport_area, pos))
}

fn compute_inline_size<B: Backend<Error = io::Error>>(
    backend: &mut B,
    height: u16,
    size: Size,
    offset_in_previous_viewport: u16,
) -> io::Result<(Rect, Position)> {
    let pos = backend.get_cursor_position()?;
    compute_inline_size_for_pos(backend, pos, height, size, offset_in_previous_viewport)
}

impl<B: Backend<Error = io::Error>> Terminal<B> {
    /// HACK: this is added
    pub fn viewport_area(&self) -> Rect {
        self.viewport_area
    }

    /// The full terminal area as last seen by `autoresize` (i.e. the whole screen, not just the inline viewport). This is the
    /// exact value `set_viewport_height`'s grow/shrink math uses, so callers that size the viewport relative to the screen
    /// (e.g. the minimal-mode overlay host) should read it here for consistency.
    pub fn last_known_area(&self) -> Rect {
        self.last_known_area
    }

    /// Record a cursor move the caller queued straight to the backend, bypassing [`Self::set_cursor_position`].
    /// An inline resize anchors the viewport on this position.
    pub fn record_cursor_position(&mut self, position: Position) {
        self.last_known_cursor_pos = position;
    }

    /// Set how the host terminal treats on-screen rows when its width shrinks.
    pub fn set_width_shrink(&mut self, width_shrink: WidthShrink) {
        self.width_shrink = width_shrink;
    }

    /// Rows from the viewport top to the cursor once the terminal has applied a resize to `new_width`.
    /// Trailing blanks do not count. An estimate that errs low leaves a stale row above the redraw and never clears a committed row.
    fn reflowed_cursor_offset(&self, new_width: u16) -> u16 {
        let top = self.viewport_area.top();
        let cursor = self.last_known_cursor_pos;
        let rows_above = cursor.y.saturating_sub(top);
        if self.width_shrink == WidthShrink::Truncates
            || new_width == 0
            || new_width >= self.viewport_area.width
        {
            return rows_above;
        }
        let last_frame = front_back(&self.buffers, self.current).1;
        let spilled = (top..cursor.y)
            .map(|y| row_extent(last_frame, y).saturating_sub(1) / new_width)
            .fold(0, u16::saturating_add);
        rows_above
            .saturating_add(spilled)
            .saturating_add(cursor.x / new_width)
    }

    /// Switch the viewport kind in place, keeping the backend alive. `Viewport::Inline` issues a cursor-position query
    /// (caller must be the only stdin reader), and both buffers reset — follow with a full redraw.
    pub fn set_viewport(&mut self, viewport: Viewport) -> io::Result<()> {
        let area = match viewport {
            Viewport::Fullscreen | Viewport::Inline(_) => {
                Rect::from((Position::ORIGIN, self.backend.size()?))
            }
            Viewport::Fixed(area) => area,
        };
        let (viewport_area, cursor_pos) = match viewport {
            Viewport::Fullscreen => (area, Position::ORIGIN),
            Viewport::Inline(height) => {
                compute_inline_size(&mut self.backend, height, area.as_size(), 0)?
            }
            Viewport::Fixed(area) => (area, area.as_position()),
        };
        let link_len = (viewport_area.width as usize) * (viewport_area.height as usize);
        self.viewport = viewport;
        self.viewport_area = viewport_area;
        self.last_known_area = area;
        self.last_known_cursor_pos = cursor_pos;
        self.buffers = [Buffer::empty(viewport_area), Buffer::empty(viewport_area)];
        self.current = 0;
        for layer in self.link_ids.iter_mut() {
            layer.clear();
            layer.resize(link_len, 0);
        }
        self.link_tables[0].clear();
        self.link_tables[1].clear();
        Ok(())
    }

    /// HACK: this is made pub
    pub fn set_viewport_area(&mut self, area: Rect) {
        let [front, back] = &mut self.buffers;
        front.resize(area);
        back.resize(area);
        let len = (area.width as usize) * (area.height as usize);
        for layer in self.link_ids.iter_mut() {
            layer.clear();
            layer.resize(len, 0);
        }
        self.link_tables[0].clear();
        self.link_tables[1].clear();
        self.viewport_area = area;
    }
}
