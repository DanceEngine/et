//! 顶栏右侧状态项与命中区域。空间不足时从左侧隐藏低优先级项。
// 由 Aelita 从上游终端组件移植并修改，来源与许可见工作区 NOTICE。

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use std::collections::HashMap;

use super::context_bar::SEPARATOR;

use crate::theme::Theme;
/// A named status bar item.
struct StatusEntry {
    /// Identifier for hit-test lookup (e.g., "context", "queue").
    id: &'static str,
    /// Pre-built styled content.
    line: Line<'static>,
    /// Display width in columns.
    width: u16,
}

/// Builder for the agent status bar.
///
/// Collect items with [`push`], then call [`render`] to lay them out right-aligned with separators and get back hit-test areas.
pub struct AgentStatusBar<'a> {
    items: Vec<StatusEntry>,
    theme: &'a Theme,
    /// Padding from the right edge of the status bar area.
    right_pad: u16,
}

impl<'a> AgentStatusBar<'a> {
    pub fn new(theme: &'a Theme) -> Self {
        Self {
            items: Vec::new(),
            theme,
            right_pad: 0,
        }
    }

    /// Items are rendered left-to-right in push order, but the entire group is right-aligned within the status bar area.
    pub fn push(&mut self, id: &'static str, line: Line<'static>) {
        let width = crate::line_utils::line_display_width_u16(&line);
        self.items.push(StatusEntry { id, line, width });
    }

    /// Prepend an item sized with [`Self::room_for_front`], so it can never push the items already pushed off the row.
    pub fn push_front(&mut self, id: &'static str, line: Line<'static>) {
        let width = crate::line_utils::line_display_width_u16(&line);
        self.items.insert(0, StatusEntry { id, line, width });
    }

    /// Columns a prepended item may take in a row `area_width` wide: what the current group and its joining separator leave.
    pub fn room_for_front(&self, area_width: u16) -> u16 {
        let joining_sep = if self.items.is_empty() {
            0
        } else {
            SEPARATOR_WIDTH
        };
        area_width.saturating_sub(self.right_pad + self.width() + joining_sep)
    }

    /// Columns the group occupies: items plus the separators between them.
    fn width(&self) -> u16 {
        let items: u16 = self.items.iter().map(|e| e.width).sum();
        let seps = (self.items.len() as u16).saturating_sub(1);
        items + seps * SEPARATOR_WIDTH
    }

    /// Render all items right-aligned into the given area. Layout: `··· item0 │ item1 │ item2`;
    /// separators appear only between items, never before the first or after the last. Returns a map
    /// from item ID to screen `Rect` for hit-testing.
    pub fn render(self, buf: &mut Buffer, area: Rect) -> HashMap<&'static str, Rect> {
        if area.height == 0 || area.width == 0 || self.items.is_empty() {
            return HashMap::new();
        }

        buf.set_style(area, Style::default().bg(self.theme.bg_base));

        let avail = area.width.saturating_sub(self.right_pad);
        if avail == 0 {
            return HashMap::new();
        }

        let sep = separator(self.theme);
        let sep_w = SEPARATOR_WIDTH;

        // Keep the rightmost (highest-priority) suffix of complete entries fitting within `avail`.
        let mut first_idx = self.items.len();
        let mut used = 0u16;
        for (idx, entry) in self.items.iter().enumerate().rev() {
            let extra = if first_idx == self.items.len() {
                entry.width
            } else {
                entry.width.saturating_add(sep_w)
            };
            if used.saturating_add(extra) <= avail {
                used = used.saturating_add(extra);
                first_idx = idx;
            } else {
                break;
            }
        }

        if first_idx == self.items.len() {
            // Even the rightmost item exceeds `avail`: truncate it with an ellipsis and omit its
            // hit rect since it cannot be painted in full.
            for last in self.items.into_iter().next_back().into_iter() {
                let clipped = crate::line_utils::truncate_line(last.line, usize::from(avail));
                let clipped_w = crate::line_utils::line_display_width_u16(&clipped).min(avail);
                let start_x = area.x.saturating_add(
                    area.width
                        .saturating_sub(self.right_pad.saturating_add(clipped_w)),
                );
                buf.set_line(start_x, area.y, &clipped, clipped_w);
            }
            return HashMap::new();
        }

        let mut areas = HashMap::new();

        let visible = &self.items[first_idx..];
        let start_x = area.x.saturating_add(
            area.width
                .saturating_sub(self.right_pad.saturating_add(used)),
        );
        let mut x = start_x;

        for (i, entry) in visible.iter().enumerate() {
            // Separator before every item except the first visible item.
            if i > 0 {
                buf.set_span(x, area.y, &sep, sep_w);
                x = x.saturating_add(sep_w);
            }

            // Render item
            buf.set_line(x, area.y, &entry.line, entry.width);
            areas.insert(
                entry.id,
                Rect {
                    x,
                    y: area.y,
                    width: entry.width,
                    height: 1,
                },
            );
            x = x.saturating_add(entry.width);
        }

        areas
    }
}

/// ` │ ` a step fainter than the chips it divides — the divider between status-bar items and between the header's title and
/// location.
pub(crate) fn separator(theme: &Theme) -> Span<'static> {
    Span::styled(format!(" {SEPARATOR} "), theme.faint().bg(theme.bg_base))
}

/// Display width of [`separator`].
const SEPARATOR_WIDTH: u16 = 3;
