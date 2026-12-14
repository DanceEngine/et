//! 终端文本的字素宽度、截断和折行区间。所有位置使用原文的 UTF-8 字节偏移。
// 本文件由 Aelita 从上游终端组件移植并修改，来源与许可见工作区 NOTICE。

#![deny(clippy::indexing_slicing)]

use std::borrow::Cow;
use std::ops::Range;

use textwrap::Options;
use unicode_segmentation::UnicodeSegmentation;

/// Whether `g` is a Unicode emoji keycap sequence (`[0-9#*]` + optional `U+FE0F` + `U+20E3`).
pub fn is_keycap_sequence(g: &str) -> bool {
    let mut chars = g.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_digit() || first == '#' || first == '*') {
        return false;
    }
    ["\u{20E3}", "\u{FE0F}\u{20E3}"].contains(&chars.as_str())
}

fn is_emoji_presentation_base(c: char) -> bool {
    [
        0x00A9, 0x00AE, 0x203C, 0x2049, 0x2122, 0x2139, 0x24C2, 0x3030, 0x303D, 0x3297, 0x3299,
    ]
    .contains(&(c as u32))
        || (0x2194..=0x21AA).contains(&(c as u32))
        || (0x231A..=0x23FA).contains(&(c as u32))
        || (0x25AA..=0x27BF).contains(&(c as u32))
        || (0x2934..=0x2935).contains(&(c as u32))
        || (0x2B05..=0x2B55).contains(&(c as u32))
        || (0x1F000..=0x1FAFF).contains(&(c as u32))
}

/// Terminal display column width of a single extended grapheme cluster, normalizing emoji VS16,
/// VS15 text presentation, keycap, ZWJ, skin-tone modifier, and regional-indicator flag sequences.
pub fn grapheme_display_width(g: &str) -> usize {
    use unicode_width::UnicodeWidthStr;

    let Some(first) = g.chars().next() else {
        return 0;
    };
    if g.len() == first.len_utf8() {
        if first.is_control() {
            return 0;
        }
        if g.len() == 1 {
            return 1;
        }
        return g.width();
    }
    if is_keycap_sequence(g)
        || (g.contains('\u{200D}')
            && (is_emoji_presentation_base(first) || (0x1F1E6..=0x1F1FF).contains(&(first as u32))))
        || {
            let mut ri_chars = g.chars();
            ri_chars
                .next()
                .is_some_and(|c| (0x1F1E6..=0x1F1FF).contains(&(c as u32)))
                && ri_chars
                    .next()
                    .is_some_and(|c| (0x1F1E6..=0x1F1FF).contains(&(c as u32)))
                && ri_chars.next().is_none()
        }
        || (is_emoji_presentation_base(first)
            && g.chars()
                .skip(1)
                .any(|c| (0x1F3FB..=0x1F3FF).contains(&(c as u32))))
    {
        return 2;
    }
    if g.contains('\u{FE0E}') {
        return g.width().min(1);
    }
    if g.contains('\u{FE0F}') && is_emoji_presentation_base(first) {
        return 2;
    }
    if first.is_control() {
        return 0;
    }
    g.width()
}

/// 终端控制字符不占显示列。制表符的宽度由输入框或文档排版显式指定。
pub fn display_width_with_tab(text: &str, tab_width: usize) -> usize {
    if text.is_ascii() {
        return text
            .bytes()
            .map(|byte| match byte {
                b'\t' => tab_width,
                0x20..=0x7e => 1,
                _ => 0,
            })
            .sum();
    }
    text.graphemes(true)
        .map(|g| {
            if g == "\t" {
                tab_width
            } else {
                grapheme_display_width(g)
            }
        })
        .sum()
}

/// 计算不含制表位的可见列宽。
pub fn display_width(text: &str) -> usize {
    display_width_with_tab(text, 0)
}

/// Truncate to at most `max_width` display columns (CJK counts 2), ending with `…` when cut; a zero budget yields an empty string.
pub fn truncate_to_width(s: &str, max_width: usize) -> Cow<'_, str> {
    if byte_offset_at_width(s, max_width) == s.len() {
        return Cow::Borrowed(s);
    }
    if max_width == 0 {
        return Cow::Borrowed("");
    }
    let end = byte_offset_at_width(s, max_width - 1);
    let Some(prefix) = s.get(..end) else {
        return Cow::Borrowed(s);
    };
    Cow::Owned(format!("{prefix}…"))
}

/// Byte offset at which display width would exceed `max_width`, or `s.len()`.
/// Never splits inside an extended grapheme cluster.
pub fn byte_offset_at_width(s: &str, max_width: usize) -> usize {
    if s.is_ascii() {
        let mut width = 0usize;
        for (i, b) in s.bytes().enumerate() {
            let bw = usize::from((0x20..=0x7E).contains(&b));
            if width + bw > max_width {
                return i;
            }
            width += bw;
        }
        return s.len();
    }
    let mut width = 0usize;
    for (i, g) in s.grapheme_indices(true) {
        let gw = grapheme_display_width(g);
        if width + gw > max_width {
            return i;
        }
        width += gw;
    }
    s.len()
}

/// Left-align `s` in `width` display columns.
/// `format!`'s `{:<width$}` pads by char count, which shears columns after wide (e.g. CJK) glyphs.
pub fn pad_to_width(s: &str, width: usize) -> String {
    let pad = width.saturating_sub(display_width(s));
    let mut out = String::with_capacity(s.len() + pad);
    out.push_str(s);
    out.extend(std::iter::repeat_n(' ', pad));
    out
}

/// 将行末空格计入区间，编辑器可将光标放在这些空格之间。
pub fn wrap_ranges<'a, O>(text: &str, width_or_options: O) -> Vec<Range<usize>>
where
    O: Into<Options<'a>>,
{
    let mut lines = wrap_ranges_trim(text, width_or_options);
    for line in &mut lines {
        let Some(rest) = text.get(line.end..) else {
            continue;
        };
        line.end += rest.bytes().take_while(|&byte| byte == b' ').count();
    }
    lines
}

/// 从折行结果恢复原始字节区间。自动加上的断词符不属于原文。
pub fn wrap_ranges_trim<'a, O>(text: &str, width_or_options: O) -> Vec<Range<usize>>
where
    O: Into<Options<'a>>,
{
    let opts = width_or_options.into();
    let mut lines: Vec<Range<usize>> = Vec::new();
    for line in textwrap::wrap(text, opts).iter() {
        match line {
            Cow::Borrowed(slice) => {
                let Some(start) = slice.as_ptr().addr().checked_sub(text.as_ptr().addr()) else {
                    continue;
                };
                if start > text.len() {
                    continue;
                }
                let end = start + slice.len();
                lines.push(start..end);
            }
            Cow::Owned(row) => {
                // 自动断词可能产生带连字符的行。原文位置仅计入匹配的字节。
                let base = lines.last().map_or(0, |range| range.end);
                let Some(rest) = text.get(base..) else { break };
                let rest = rest.trim_start_matches(' ');
                let start = text.len() - rest.len();
                let count: usize = rest
                    .chars()
                    .zip(row.chars())
                    .take_while(|(a, b)| a == b)
                    .map(|(c, _)| c.len_utf8())
                    .sum();
                lines.push(start..start + count);
            }
        }
    }
    lines
}
