//! 提示区列表。鼠标命中与绘制共用可见行窗口。
// 本文件由 Aelita 从上游终端组件移植并修改，来源与许可见工作区 NOTICE。

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use crate::theme::Theme;

/// Rows shown before the list scrolls (matches the historical picker cap).
const MAX_ROWS: usize = 15;

/// List geometry: row count and cursor position.
/// Construct per call; every method derives the same scroll window from these two fields, so the render, hit-test, and height paths cannot drift.
pub struct ListOverlay {
    pub len: usize,
    pub selected: usize,
}

/// Per-row style context handed to the row-content closure.
pub struct RowCtx {
    pub is_cursor: bool,
    /// Resolved row background (cursor rows get the visual-selection bg).
    pub row_bg: Color,
    /// Width available for the row's content.
    pub content_width: u16,
}

impl ListOverlay {
    /// Overlay height: title plus rows (at most `MAX_ROWS`), capped at 60% of the screen, plus one padding row.
    pub fn height(&self, screen_h: u16) -> u16 {
        let rows = self.len.min(MAX_ROWS) as u16;
        let h = 2 + rows;
        let cap = (screen_h as u32 * 60 / 100).max(6) as u16;
        h.min(cap) + 1
    }

    /// Rows that fit in `area` (title and padding excluded).
    fn visible_rows(area: Rect) -> usize {
        if area.height < 4 {
            usize::from(area.height)
        } else {
            usize::from(area.height - 3)
        }
    }

    /// First visible row index (keeps the cursor inside the window).
    fn scroll_offset(&self, visible_rows: usize) -> usize {
        if visible_rows > 0 && self.selected >= visible_rows {
            self.selected - visible_rows + 1
        } else {
            0
        }
    }

    /// Row index under a screen position, or `None` when the position misses the rows.
    pub fn row_at(&self, area: Rect, col: u16, row: u16) -> Option<usize> {
        if area.height == 0 || area.width == 0 {
            return None;
        }
        if col < area.x || col >= area.right() {
            return None;
        }
        if row < area.y || row >= area.bottom() {
            return None;
        }
        let first = if area.height < 4 { area.y } else { area.y + 2 };
        if row < first {
            return None;
        }
        let visible_rows = Self::visible_rows(area);
        let rel = (row - first) as usize;
        if rel >= visible_rows {
            return None;
        }
        let idx = self.scroll_offset(visible_rows) + rel;
        (idx < self.len).then_some(idx)
    }

    /// Render the overlay: bg fill, accent bar, title, then the visible window of rows.
    /// `row_line(idx, ctx)` produces each row's content; cursor and row backgrounds are painted here.
    pub fn render(
        &self,
        buf: &mut Buffer,
        area: Rect,
        title: &str,
        theme: &Theme,
        mut row_line: impl FnMut(usize, &RowCtx) -> Line<'static>,
    ) {
        let area = area.intersection(buf.area);
        if area.height == 0 || area.width == 0 {
            return;
        }

        let bg = theme.bg_light;
        let bottom = area.bottom();
        buf.set_style(area, Style::default().bg(bg));

        let accent_style = Style::default().fg(theme.accent_user);
        for row in area.y..bottom {
            let Some(cell) = buf.cell_mut((area.x, row)) else {
                continue;
            };
            if area.width >= 10 {
                cell.set_symbol("▎");
                cell.set_style(accent_style);
            }
        }

        let padding = if area.width < 10 { 0 } else { 3 };
        let content_x = area.x.saturating_add(padding);
        let content_w = area.width.saturating_sub(if padding == 0 { 0 } else { 5 });

        let title_style = Style::default()
            .fg(theme.accent_user)
            .add_modifier(Modifier::BOLD);
        let mut y = area.y.saturating_add(1);
        if area.height >= 4 && y < bottom {
            buf.set_line(
                content_x,
                y,
                &Line::from(Span::styled(title, title_style)),
                content_w,
            );
        }
        y = if area.height < 4 {
            area.y
        } else {
            y.saturating_add(1)
        };

        let visible_rows = Self::visible_rows(area);
        let scroll_offset = self.scroll_offset(visible_rows);

        for i in (scroll_offset..self.len).take(visible_rows) {
            if y >= bottom {
                break;
            }
            let is_cursor = i == self.selected;
            let row_rect = Rect {
                x: content_x.saturating_sub(1).max(area.x),
                y,
                width: content_w.saturating_add(2),
                height: 1,
            }
            .intersection(area);
            if row_rect.width > 0 {
                buf.set_style(row_rect, Style::default().bg(bg));
            }

            let ctx = RowCtx {
                is_cursor,
                row_bg: bg,
                content_width: content_w,
            };
            let line = row_line(i, &ctx);
            buf.set_line(content_x, y, &line, content_w);
            // Selection band on RGB themes; reverse video on the terminal
            // theme (patched over the rendered row).
            if is_cursor && row_rect.width > 0 {
                buf.set_style(row_rect, theme.selection_overlay());
            }
            y = y.saturating_add(1);
        }
    }
}
