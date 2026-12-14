//! 将进度拆成完整字符和八分之一字符，供状态栏和工具详情使用。
// 本文件由 Aelita 从上游终端组件移植并修改，来源与许可见工作区 NOTICE。

use ratatui::style::{Color, Style};
use ratatui::text::Span;

/// LEFT-fractional block glyphs, indexed 0..=8 (0 is empty, 8 is full).
const BLOCKS: [&str; 9] = ["", "▏", "▎", "▍", "▌", "▋", "▊", "▉", "█"];

/// Split a fill fraction into (whole cells, remainder eighths).
fn cell_breakdown(width: u16, value: f32) -> (u16, usize) {
    let value = value.clamp(0.0, 1.0);
    let total_eighths = (value * width as f32 * 8.0).round() as u16;
    let full = (total_eighths / 8).min(width);
    let remainder = (total_eighths % 8) as usize;
    (full, remainder)
}

/// Per-cell `(symbol, is_filled)` for a `width`-cell bar at `value` fill.
/// Single source of truth for both renderers below.
fn bar_cells(width: u16, value: f32) -> impl Iterator<Item = (&'static str, /* filled */ bool)> {
    let (full, remainder) = cell_breakdown(width, value);
    let glyphs = &BLOCKS;
    (0..width).map(move |i| {
        if i < full {
            (glyphs.last().copied().unwrap_or("█"), true)
        } else if i == full && remainder > 0 {
            (glyphs.get(remainder).copied().unwrap_or(" "), true)
        } else {
            (" ", false)
        }
    })
}

/// Compute the fill-bar width (capped at `max_bar`) remaining after reserving `chrome_width`
/// columns for surrounding brackets, spacing, and percentage text.
pub fn fit_bar_width(available: u16, max_bar: u16, chrome_width: usize) -> u16 {
    (available as usize)
        .saturating_sub(chrome_width)
        .min(max_bar as usize) as u16
}

/// Build a progress bar as styled spans (one per cell).
///
/// Each span has `fg` on `bg`, suitable for composing into a `Line`.
pub fn progress_bar_spans(width: u16, value: f32, fg: Color, bg: Color) -> Vec<Span<'static>> {
    let fg_style = Style::default().fg(fg).bg(bg);
    let bg_style = Style::default().bg(bg);
    bar_cells(width, value)
        .map(|(symbol, filled)| {
            let style = if filled { fg_style } else { bg_style };
            Span::styled(symbol.to_string(), style)
        })
        .collect()
}
