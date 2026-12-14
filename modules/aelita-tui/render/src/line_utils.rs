//! 保留样式的行复制、折行与列宽裁剪。
// 本文件由 Aelita 从上游终端组件移植并修改，来源与许可见工作区 NOTICE。

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;

pub use crate::width::{byte_offset_at_width, display_width, grapheme_display_width};

/// True for a character unsafe to render from untrusted or server-supplied text.
/// Controls can inject terminal escapes, invisible format characters (Unicode Cf) hide or reorder text,
/// and line separators break a row. The prepended concatenation marks are Cf too but render visibly, so they stay.
pub fn is_unsafe_display_char(c: char) -> bool {
    c.is_control()
        || ([
            '\u{00AD}',
            '\u{061C}',
            '\u{180E}',
            '\u{200B}',
            '\u{200E}',
            '\u{200F}',
            '\u{FEFF}',
            '\u{E0001}',
        ]
        .contains(&c)
            || ('\u{2028}'..='\u{202E}').contains(&c)
            || ('\u{2060}'..='\u{206F}').contains(&c)
            || ('\u{FFF9}'..='\u{FFFB}').contains(&c)
            || ('\u{13430}'..='\u{1343F}').contains(&c)
            || ('\u{1BCA0}'..='\u{1BCA3}').contains(&c)
            || ('\u{1D173}'..='\u{1D17A}').contains(&c))
}

/// Clone a borrowed ratatui `Line` into an owned `'static` line.
pub fn line_to_static(line: &Line<'_>) -> Line<'static> {
    Line {
        style: line.style,
        alignment: line.alignment,
        spans: line
            .spans
            .iter()
            .map(|s| Span {
                style: s.style,
                content: std::borrow::Cow::Owned(s.content.to_string()),
            })
            .collect(),
    }
}

/// Append owned copies of borrowed lines to `out`.
pub fn push_owned_lines(src: &[Line<'_>], out: &mut Vec<Line<'static>>) {
    for l in src {
        out.push(line_to_static(l));
    }
}

/// Polyfill for nightly-only [`str::floor_char_boundary`].
/// Snaps a byte index down to the nearest char boundary.
pub fn floor_char_boundary(s: &str, index: usize) -> usize {
    let index = index.min(s.len());
    let mut i = index;
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Like [`crate::width::truncate_to_width`] but returns an owned `String`.
pub fn truncate_str(s: &str, max_width: usize) -> String {
    crate::width::truncate_to_width(s, max_width).into_owned()
}

/// Display width of `line` in terminal columns, summing span widths with saturation.
#[must_use]
pub fn line_display_width(line: &Line<'_>) -> usize {
    line.spans
        .iter()
        .map(|s| display_width(s.content.as_ref()))
        .fold(0usize, usize::saturating_add)
}

/// Display width of `line` in terminal columns, saturating at `u16::MAX`.
#[must_use]
pub fn line_display_width_u16(line: &Line<'_>) -> u16 {
    u16::try_from(line_display_width(line)).unwrap_or(u16::MAX)
}

/// Count characters retained by [`render_raw_wrapped_text`] after stripping control and
/// invisible/bidi format characters, saturating at `u16::MAX`.
#[must_use]
pub fn raw_wrapped_char_count(text: &str) -> u16 {
    u16::try_from(text.chars().filter(|&c| !is_unsafe_display_char(c)).count()).unwrap_or(u16::MAX)
}

/// Physical row count needed to paint `text` via [`render_raw_wrapped_text`] across `width`
/// columns (clamped to at least 1), returning `0` when no safe characters remain.
#[must_use]
pub fn raw_wrapped_row_count(text: &str, width: u16) -> u16 {
    raw_wrapped_char_count(text).div_ceil(width.max(1))
}

/// Paint `text` character-by-character across `area.width` columns (clamped to at least 1)
/// starting at `start_y` up to `bottom` (exclusive), skipping control and invisible/bidi format
/// characters so native terminal selection copies verbatim without wrap-inserted spaces.
/// When `center_single_row` is `true` and the sanitized text fits on one row, it is centered
/// within `area.width`. Returns the next free row (`start_y` if no safe characters remain),
/// clamped to `bottom`.
pub fn render_raw_wrapped_text(
    buf: &mut Buffer,
    area: Rect,
    start_y: u16,
    bottom: u16,
    text: &str,
    style: Style,
    center_single_row: bool,
) -> u16 {
    if start_y >= bottom {
        return bottom;
    }
    let full_width = area.width.max(1);
    let x_offset = if center_single_row {
        let count = raw_wrapped_char_count(text);
        if count <= full_width {
            (full_width - count) / 2
        } else {
            0
        }
    } else {
        0
    };
    let buf_area = *buf.area();
    let max_col = area.right().min(buf_area.right());
    let max_row = bottom.min(buf_area.bottom());
    let mut last_row: Option<u16> = None;
    for (i, ch) in text
        .chars()
        .filter(|&c| !is_unsafe_display_char(c))
        .enumerate()
    {
        if i >= usize::from(u16::MAX) {
            break;
        }
        let Ok(idx) = u16::try_from(i) else {
            break;
        };
        let col = area
            .x
            .saturating_add(x_offset)
            .saturating_add(idx % full_width);
        let row = start_y.saturating_add(idx / full_width);
        if row >= bottom {
            return bottom;
        }
        last_row = Some(row);
        if col >= max_col || row >= max_row {
            continue;
        }
        let Some(cell) = buf.cell_mut((col, row)) else {
            continue;
        };

        cell.set_char(ch).set_style(style);
    }
    last_row.map_or(start_y, |row| row.saturating_add(1).min(bottom))
}

/// Normalize line endings (`\r\n` and `\r` become `\n`) without allocating when the input has no carriage returns.
#[must_use]
pub fn normalize_line_endings(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.contains('\r') {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut segments = text.split('\r');
    out.extend(segments.next());
    for seg in segments {
        out.push('\n');
        out.push_str(seg.strip_prefix('\n').unwrap_or(seg));
    }
    std::borrow::Cow::Owned(out)
}

/// Truncate on the span where the budget runs out and append `…` in that span's style. Unchanged if it already fits.
pub fn truncate_line<'a>(line: Line<'a>, max_width: usize) -> Line<'a> {
    if max_width == 0 {
        return Line::from(vec![]);
    }

    let total: usize = line.spans.iter().map(|s| display_width(&s.content)).sum();
    if total <= max_width {
        return line;
    }

    // Need room for the ellipsis (1 column).
    let budget = max_width.saturating_sub(1);
    let mut used = 0usize;
    let mut out: Vec<Span<'a>> = Vec::new();

    for span in line.spans {
        let sw = display_width(&span.content);
        if used + sw <= budget {
            // Entire span fits.
            used += sw;
            out.push(span);
        } else {
            // Partial fit: truncate this span
            let remaining = budget - used;
            if remaining > 0 {
                let truncated = take_width(&span.content, remaining);
                out.push(Span::styled(truncated, span.style));
            }
            // Append ellipsis with the style of the last emitted span, or the truncated span when nothing fit.
            let ellipsis_style = out.last().map_or(span.style, |s| s.style);
            out.push(Span::styled("\u{2026}", ellipsis_style));
            return Line::from(out);
        }
    }

    // Shouldn't reach here (total > max_width checked above), but be safe.
    Line::from(out)
}

/// Clip on grapheme boundaries (no ellipsis) or pad with spaces so every column is a real cell.
/// Otherwise a wider glyph strands a stale cell (ghost glyphs beside tables). `width` must be bounded: the pad allocates `width - total` spaces.
pub fn fit_line_to_width<'a>(line: Line<'a>, width: usize) -> Line<'a> {
    let total: usize = line.spans.iter().map(|s| display_width(&s.content)).sum();
    if total == width {
        return line;
    }

    let Line {
        style,
        alignment,
        mut spans,
    } = line;

    if total < width {
        spans.push(Span::raw(" ".repeat(width - total)));
        return Line {
            style,
            alignment,
            spans,
        };
    }

    // Wider than width: clip on grapheme boundaries, no ellipsis.
    let mut out: Vec<Span<'a>> = Vec::new();
    let mut used = 0usize;
    for span in spans {
        let sw = display_width(&span.content);
        if used + sw <= width {
            used += sw;
            out.push(span);
            if used == width {
                break;
            }
            continue;
        }
        // This span straddles the boundary: take whole graphemes that fit
        let remaining = width - used;
        let mut taken = String::new();
        let mut taken_width = 0usize;
        for g in span.content.graphemes(true) {
            let gw = grapheme_display_width(g);
            if taken_width + gw > remaining {
                break;
            }
            taken_width += gw;
            taken.push_str(g);
        }
        if !taken.is_empty() {
            out.push(Span::styled(taken, span.style));
            used += taken_width;
        }
        // A straddling wide grapheme leaves a 1-column gap; pad it.
        if used < width {
            out.push(Span::raw(" ".repeat(width - used)));
        }
        break;
    }

    Line {
        style,
        alignment,
        spans: out,
    }
}

/// Take the first `n` display columns from a string.
fn take_width(s: &str, n: usize) -> String {
    let Some(prefix) = s.get(..byte_offset_at_width(s, n)) else {
        return String::new();
    };
    prefix.to_owned()
}

/// Fit `(type, description, activity, meta)` in `avail`. Drop description first, then meta, then truncate activity, then type.
pub fn cascade_truncate(
    avail: usize,
    type_text: &str,
    description: &str,
    activity_text: &str,
    meta_text: &str,
) -> (String, String, String, String) {
    let type_w = display_width(type_text);
    let activity_w = display_width(activity_text);
    let meta_w = display_width(meta_text);
    let overhead = type_w + activity_w + meta_w;
    if overhead <= avail {
        let desc_max = avail - overhead;
        (
            type_text.to_string(),
            truncate_str(description, desc_max),
            activity_text.to_string(),
            meta_text.to_string(),
        )
    } else {
        let mut budget = avail;
        let td = if type_w <= budget {
            budget -= type_w;
            type_text.to_string()
        } else {
            let s = truncate_str(type_text, budget);
            budget = 0;
            s
        };
        let ad = if budget == 0 {
            String::new()
        } else if activity_w <= budget {
            budget -= activity_w;
            activity_text.to_string()
        } else {
            let s = truncate_str(activity_text, budget);
            budget = 0;
            s
        };
        let md = if budget == 0 {
            String::new()
        } else if meta_w <= budget {
            meta_text.to_string()
        } else {
            truncate_str(meta_text, budget)
        };
        (td, String::new(), ad, md)
    }
}
