//! 用同一滚动比例计算滑块位置与鼠标跳转行，支持超过 65535 行的记录。
// 本文件由 Aelita 从上游终端组件移植并修改，来源与许可见工作区 NOTICE。

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::widgets::Widget as _;
use tui_scrollbar::ScrollBar;
use tui_scrollbar::ScrollLengths;
use tui_scrollbar::{SUBCELL, ScrollMetrics};
/// Number of columns reserved between content and the scrollbar track.
const SCROLLBAR_GAP_COLS: u16 = 1;

/// Width of the scrollbar track itself (in terminal cells).
const SCROLLBAR_TRACK_COLS: u16 = 1;

/// Total columns reserved for scrollbar UI (gap + track).
pub const SCROLLBAR_TOTAL_COLS: u16 = SCROLLBAR_GAP_COLS + SCROLLBAR_TRACK_COLS;

/// Always reserves the track plus a blank gap. `(content_area, None)` when too narrow.
/// Use [`maybe_split_for_scrollbar`] to reserve only when the bar will be shown.
pub fn split_area_for_scrollbar(area: Rect) -> (Rect, Option<Rect>) {
    if area.width <= SCROLLBAR_TOTAL_COLS {
        return (area, None);
    }

    let content_width = area.width.saturating_sub(SCROLLBAR_TOTAL_COLS);
    let content_area = Rect {
        x: area.x,
        y: area.y,
        width: content_width,
        height: area.height,
    };
    let scrollbar_area = Rect {
        x: area.right().saturating_sub(1),
        y: area.y,
        width: SCROLLBAR_TRACK_COLS,
        height: area.height,
    };

    (content_area, Some(scrollbar_area))
}

/// Unlike [`split_area_for_scrollbar`], this gives full width to content when scrollbar won't be shown (`total_lines <= viewport_lines`).
///
/// Use this when you know the content height before splitting.
pub fn maybe_split_for_scrollbar(area: Rect, total_lines: usize) -> (Rect, Option<Rect>) {
    if needs_scrollbar(total_lines, area.height) {
        split_area_for_scrollbar(area)
    } else {
        (area, None)
    }
}

/// Whether the scrollbar should be shown (content overflows viewport).
pub fn needs_scrollbar(total_lines: usize, viewport_lines: u16) -> bool {
    total_lines > usize::from(viewport_lines)
}

/// Track plus one column of slop: a thumb flush against a border is read as a two-column widget, so near-miss presses must still grab.
pub fn scrollbar_grab_zone(track: Rect) -> Rect {
    let x = track.x.saturating_sub(SCROLLBAR_GAP_COLS);
    Rect {
        x,
        y: track.y,
        width: (track.x - x).saturating_add(track.width).saturating_add(1),
        height: track.height,
    }
}

/// Result of mapping a scrollbar click/drag position to a scroll offset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollbarClickResult {
    /// Jump to the very top (click on first row of track).
    Top,
    /// Jump to the very bottom (click on last row of track).
    Bottom,
    /// Set scroll offset to this value (proportional position).
    Offset(usize),
}

/// Inverse of the renderer's `ScrollMetrics`, so a click lands where the thumb is drawn.
/// First/last row is Top/Bottom; otherwise the thumb is centered on the click.
pub fn scrollbar_click_to_offset(
    cell_index: u16,
    track_cells: u16,
    total_lines: usize,
    viewport_lines: u16,
) -> ScrollbarClickResult {
    if track_cells == 0 {
        return ScrollbarClickResult::Top;
    }

    if cell_index == 0 {
        return ScrollbarClickResult::Top;
    }
    if cell_index >= track_cells.saturating_sub(1) {
        return ScrollbarClickResult::Bottom;
    }

    let lengths = ScrollLengths {
        content_len: total_lines,
        viewport_len: viewport_lines as usize,
    };
    let metrics = ScrollMetrics::new(lengths, 0, track_cells);

    // Center the thumb on the clicked cell (same as tui_scrollbar JumpToClick).
    let position = (cell_index as usize)
        .saturating_mul(SUBCELL)
        .saturating_add(SUBCELL / 2);
    let half_thumb = metrics.thumb_len() / 2;
    let thumb_start = position.saturating_sub(half_thumb);
    let offset = metrics.offset_for_thumb_start(thumb_start);

    ScrollbarClickResult::Offset(offset)
}

/// Paint the thumb with a space glyph backed by `bg(fg)` (or `REVERSED` without color / on `Reset`)
/// so emulators cover the full line-gap box and native Shift+drag selection never copies `█`.
fn thumb_fill_style(thumb_style: Style, has_color: bool) -> Style {
    if !has_color {
        return Style::new().add_modifier(Modifier::REVERSED);
    }
    match thumb_style.fg {
        Some(fg) if fg != Color::Reset => thumb_style.bg(fg),
        _ => thumb_style.add_modifier(Modifier::REVERSED),
    }
}

pub fn render_scrollbar_styled(
    buf: &mut Buffer,
    scrollbar_area: Option<Rect>,
    total_lines: usize,
    viewport_lines: u16,
    offset: usize,
    track_style: Style,
    thumb_style: Style,
) {
    let Some(scrollbar_area) = scrollbar_area else {
        return;
    };

    if scrollbar_area.width == 0 || scrollbar_area.height == 0 {
        return;
    }

    if !needs_scrollbar(total_lines, viewport_lines) {
        return;
    }

    let lengths = ScrollLengths {
        content_len: total_lines,
        viewport_len: viewport_lines as usize,
    };

    let scrollbar = ScrollBar::vertical(lengths).offset(offset);

    // Render into ratatui-core scratch buffer
    let core_area = Rect {
        x: scrollbar_area.x,
        y: scrollbar_area.y,
        width: scrollbar_area.width,
        height: scrollbar_area.height,
    };
    let mut scratch = Buffer::empty(core_area);
    (&scrollbar).render(core_area, &mut scratch);

    // Copy to ratatui buffer with custom styling (spaces only so native drag-select trims cleanly)
    let thumb_fill = thumb_fill_style(thumb_style, thumb_style.fg != Some(Color::Reset));
    for row in 0..scrollbar_area.height {
        let x = scrollbar_area.x;
        let y = scrollbar_area.y + row;
        let Some(src) = scratch.cell((x, y)) else {
            continue;
        };
        let Some(dst) = buf.cell_mut((x, y)) else {
            continue;
        };
        dst.set_symbol(" ");
        if src.symbol() == " " {
            dst.set_style(track_style);
        } else {
            dst.set_style(thumb_fill);
        }
    }
}
