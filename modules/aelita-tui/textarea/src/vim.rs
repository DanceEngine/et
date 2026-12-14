//! Vim 模式的计数、动作、文本对象和操作符组合。
// 本文件由 Aelita 从上游终端组件移植并修改，来源与许可见工作区 NOTICE。

use std::ops::Range;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use unicode_segmentation::UnicodeSegmentation;

use crate::textarea::{TextArea, TextElement};

/// Upper bound on numeric count prefixes so inputs such as `999999999x` cannot stall the UI.
pub const MAX_VIM_COUNT: usize = 10_000;

/// Default logical line step for `Ctrl+u` / `Ctrl+d` when no count prefix is entered.
const HALF_PAGE_LINES: usize = 10;

/// Safety cap (1 MiB) for count-repeated paste payloads.
const MAX_REPEAT_BYTES: usize = 1024 * 1024;

/// Active Vim editing sub-mode when prompt Vim mode is enabled on [`TextArea`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum VimMode {
    Normal,
    #[default]
    Insert,
    Visual,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Operator {
    Delete,
    Change,
    Yank,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum PendingKey {
    #[default]
    None,
    /// Saw `g`, waiting for second `g` (`gg`).
    G,
    /// Saw `r`, waiting for replacement character (`r<char>`).
    Replace,
    /// Saw `i` or `a` after an operator, waiting for a text-object target.
    TextObject(bool),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Motion {
    Left,
    Right,
    Up,
    Down,
    WordForward,
    WordBackward,
    WordEnd,
    LineStart,
    FirstNonWs,
    LineEnd,
    BufferTop(bool),
    BufferBottom(bool),
    HalfPageUp(bool),
    HalfPageDown(bool),
}

/// Per-`TextArea` Vim modal state (disabled by default).
#[derive(Debug, Clone)]
pub struct VimState {
    enabled: bool,
    mode: VimMode,
    pending_operator: Option<Operator>,
    operator_count: Option<usize>,
    count: Option<usize>,
    pending_key: PendingKey,
    visual_anchor: Option<usize>,
    register: String,
    register_linewise: bool,
    register_populated: bool,
}

impl Default for VimState {
    fn default() -> Self {
        Self::new()
    }
}

impl VimState {
    /// Create a disabled Vim state defaulted to [`VimMode::Insert`].
    pub fn new() -> Self {
        Self {
            enabled: false,
            mode: VimMode::Insert,
            pending_operator: None,
            operator_count: None,
            count: None,
            pending_key: PendingKey::None,
            visual_anchor: None,
            register: String::new(),
            register_linewise: false,
            register_populated: false,
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn mode(&self) -> VimMode {
        self.mode
    }

    /// True when an operator, numeric count prefix, `g`, `r`, or text-object modifier is awaiting completion.
    pub fn has_pending(&self) -> bool {
        self.pending_operator.is_some()
            || self.operator_count.is_some()
            || self.count.is_some()
            || self.pending_key != PendingKey::None
    }

    pub(crate) fn clear_pending(&mut self) {
        self.pending_operator = None;
        self.operator_count = None;
        self.count = None;
        self.pending_key = PendingKey::None;
    }

    /// Clear transient modal selection and pending keys after the entire buffer is replaced.
    pub(crate) fn reset_for_replaced_text(&mut self) {
        self.clear_pending();
        self.visual_anchor = None;
        if self.mode == VimMode::Visual {
            self.mode = if self.enabled {
                VimMode::Normal
            } else {
                VimMode::Insert
            };
        }
    }

    fn push_digit(&mut self, digit: usize) {
        let next = self
            .count
            .unwrap_or(0)
            .saturating_mul(10)
            .saturating_add(digit)
            .min(MAX_VIM_COUNT);
        self.count = Some(next);
    }

    fn take_count_raw(&mut self) -> Option<usize> {
        let op = self.operator_count.take();
        let motion = self.count.take();
        match (op, motion) {
            (None, None) => None,
            (Some(a), None) | (None, Some(a)) => Some(a.clamp(1, MAX_VIM_COUNT)),
            (Some(a), Some(b)) => Some(a.saturating_mul(b).clamp(1, MAX_VIM_COUNT)),
        }
    }

    fn take_count(&mut self) -> usize {
        self.take_count_raw().unwrap_or(1)
    }

    fn set_register(&mut self, text: String, linewise: bool) {
        self.register = text;
        self.register_linewise = linewise;
        self.register_populated = true;
    }
}

pub(crate) fn is_bare_esc(event: &KeyEvent) -> bool {
    event.code == KeyCode::Esc
        && !event
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
}

fn is_ctrl(event: &KeyEvent, expected: char) -> bool {
    event
        .code
        .as_char()
        .is_some_and(|c| c.eq_ignore_ascii_case(&expected))
        && event.modifiers == KeyModifiers::CONTROL
}

fn plain_char(event: &KeyEvent) -> Option<char> {
    let KeyCode::Char(ch) = event.code else {
        return None;
    };
    let blocked = KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER;
    if event.modifiers.intersects(blocked) && !crate::is_altgr(event.modifiers) {
        return None;
    }
    if ch.is_ascii_lowercase() && event.modifiers.contains(KeyModifiers::SHIFT) {
        Some(ch.to_ascii_uppercase())
    } else {
        Some(ch)
    }
}

fn char_at(text: &str, pos: usize) -> Option<(char, usize)> {
    let ch = text.get(pos..)?.chars().next()?;
    Some((ch, pos + ch.len_utf8()))
}

fn prev_char_at(text: &str, pos: usize) -> Option<(usize, char)> {
    text.get(..pos)?.char_indices().next_back()
}

fn first_non_ws_in_line(text: &str, elements: &[TextElement], line: Range<usize>) -> usize {
    let Some(slice) = text.get(line.clone()) else {
        return line.start;
    };
    for (offset, ch) in slice.char_indices() {
        match element_at(text, elements, line.start + offset) {
            Some(elem) => return elem.start,
            None => { /* 当前位置按普通字素处理。 */ }
        }
        if !ch.is_whitespace() {
            return line.start + offset;
        }
    }
    line.start
}

fn is_newline_grapheme(grapheme: &str) -> bool {
    grapheme == "\n" || grapheme == "\r\n"
}

fn grapheme_class(grapheme: &str) -> u8 {
    if is_newline_grapheme(grapheme) {
        return 0;
    }
    let mut chars = grapheme.chars();
    let Some(first) = chars.next() else {
        return 0;
    };
    let cls = TextArea::vim_char_class(first);
    if cls != 2 {
        return cls;
    }
    chars
        .find(|c| c.is_alphanumeric() || *c == '_')
        .map_or(cls, |_| 1)
}

fn non_empty_element_range(text: &str, element: &TextElement) -> Option<Range<usize>> {
    let start = text.floor_char_boundary(element.range.start.min(text.len()));
    let end = text.floor_char_boundary(element.range.end.min(text.len()));
    (start < end).then_some(start..end)
}

fn element_at(text: &str, elements: &[TextElement], pos: usize) -> Option<Range<usize>> {
    elements
        .iter()
        .filter_map(|e| non_empty_element_range(text, e))
        .find(|r| pos >= r.start && pos < r.end)
}

fn first_element_starting_in(
    text: &str,
    elements: &[TextElement],
    after_exclusive: usize,
    before_exclusive: usize,
) -> Option<usize> {
    elements
        .iter()
        .filter_map(|e| non_empty_element_range(text, e))
        .filter(|r| r.start > after_exclusive && r.start < before_exclusive)
        .map(|r| r.start)
        .min()
}

fn element_strictly_containing(
    text: &str,
    elements: &[TextElement],
    pos: usize,
) -> Option<Range<usize>> {
    elements
        .iter()
        .filter_map(|e| non_empty_element_range(text, e))
        .find(|r| pos > r.start && pos < r.end)
}

fn element_ending_or_containing(
    text: &str,
    elements: &[TextElement],
    pos: usize,
) -> Option<Range<usize>> {
    elements
        .iter()
        .filter_map(|e| non_empty_element_range(text, e))
        .find(|r| pos > r.start && pos <= r.end)
}

fn word_forward_step(text: &str, elements: &[TextElement], pos: usize) -> usize {
    let pos = text.floor_char_boundary(pos.min(text.len()));
    let (base, mut i, mut saw_newline, mut iter) = match element_at(text, elements, pos) {
        Some(elem) => {
            let Some(slice) = text.get(elem.end..) else {
                return text.len();
            };
            (
                elem.end,
                elem.end,
                false,
                slice.grapheme_indices(true).peekable(),
            )
        }
        None => {
            let Some(slice) = text.get(pos..) else {
                return text.len();
            };
            let mut iter = slice.grapheme_indices(true).peekable();
            let Some((_, g0)) = iter.next() else {
                return text.len();
            };
            let mut i = pos + g0.len();
            match element_strictly_containing(text, elements, i) {
                Some(elem) => return elem.start,
                None => { /* 当前位置按普通字素处理。 */ }
            }
            let cls0 = grapheme_class(g0);
            if cls0 != 0 {
                while let Some(&(off, g)) = iter.peek() {
                    let abs = pos + off;
                    if element_at(text, elements, abs).is_some() || grapheme_class(g) != cls0 {
                        break;
                    }
                    i = abs + g.len();
                    iter.next();
                }
            }
            (pos, i, is_newline_grapheme(g0), iter)
        }
    };
    while let Some(&(off, g)) = iter.peek() {
        let abs = base + off;
        if element_at(text, elements, abs).is_some() {
            break;
        }
        if is_newline_grapheme(g) {
            if saw_newline {
                break;
            }
            saw_newline = true;
            i = abs + g.len();
            iter.next();
        } else if grapheme_class(g) == 0 {
            i = abs + g.len();
            iter.next();
        } else {
            break;
        }
    }
    element_strictly_containing(text, elements, i).map_or(i, |elem| elem.start)
}

fn word_forward_operator_end(
    text: &str,
    elements: &[TextElement],
    pos: usize,
    count: usize,
    op: Operator,
) -> usize {
    let mut cur = text.floor_char_boundary(pos.min(text.len()));
    for _ in 0..count.saturating_sub(1) {
        let next = word_forward_step(text, elements, cur);
        if next == cur {
            break;
        }
        cur = next;
    }
    match element_at(text, elements, cur) {
        Some(elem) => {
            let base = elem.end;
            let mut i = base;
            if op != Operator::Change {
                match text.get(base..) {
                    Some(slice) => {
                        for (off, g) in slice.grapheme_indices(true) {
                            let abs = base + off;
                            if element_at(text, elements, abs).is_some()
                                || is_newline_grapheme(g)
                                || grapheme_class(g) != 0
                            {
                                break;
                            }
                            i = abs + g.len();
                        }
                    }
                    None => { /* 保留当前光标位置。 */ }
                }
            }
            return element_strictly_containing(text, elements, i).map_or(i, |e| e.start);
        }
        None => { /* 当前位置按普通字素处理。 */ }
    }
    let Some(slice) = text.get(cur..) else {
        return text.len();
    };
    let mut iter = slice.grapheme_indices(true).peekable();
    let Some((_, g0)) = iter.next() else {
        return text.len();
    };
    let mut i = cur + g0.len();
    match element_strictly_containing(text, elements, i) {
        Some(elem) => return elem.start,
        None => { /* 当前位置按普通字素处理。 */ }
    }
    let cls0 = grapheme_class(g0);
    if cls0 != 0 {
        while let Some(&(off, g)) = iter.peek() {
            let abs = cur + off;
            if element_at(text, elements, abs).is_some() || grapheme_class(g) != cls0 {
                break;
            }
            i = abs + g.len();
            iter.next();
        }
        if op != Operator::Change {
            while let Some(&(off, g)) = iter.peek() {
                let abs = cur + off;
                if element_at(text, elements, abs).is_some()
                    || is_newline_grapheme(g)
                    || grapheme_class(g) != 0
                {
                    break;
                }
                i = abs + g.len();
                iter.next();
            }
        }
        return element_strictly_containing(text, elements, i).map_or(i, |e| e.start);
    }
    if is_newline_grapheme(g0) {
        return cur;
    }
    while let Some(&(off, g)) = iter.peek() {
        let abs = cur + off;
        if element_at(text, elements, abs).is_some()
            || is_newline_grapheme(g)
            || grapheme_class(g) != 0
        {
            break;
        }
        i = abs + g.len();
        iter.next();
    }
    element_strictly_containing(text, elements, i).map_or(i, |e| e.start)
}

fn word_backward_step(text: &str, elements: &[TextElement], pos: usize) -> usize {
    let mut i = text.floor_char_boundary(pos.min(text.len()));
    if i == 0 {
        return 0;
    }
    match element_strictly_containing(text, elements, i) {
        Some(elem) => return elem.start,
        None => { /* 当前位置按普通字素处理。 */ }
    }
    let Some(slice) = text.get(..i) else {
        return 0;
    };
    let mut iter = slice.grapheme_indices(true).rev().peekable();
    let mut saw_newline = false;
    while let Some(&(prev, g)) = iter.peek() {
        if element_ending_or_containing(text, elements, i).is_some()
            || element_at(text, elements, prev).is_some()
        {
            break;
        }
        if is_newline_grapheme(g) {
            if saw_newline
                && text
                    .get(i..)
                    .is_some_and(|rest| rest.starts_with('\n') || rest.starts_with("\r\n"))
            {
                return i;
            }
            saw_newline = true;
            i = prev;
            iter.next();
        } else if grapheme_class(g) == 0 {
            i = prev;
            iter.next();
        } else {
            break;
        }
    }
    match element_ending_or_containing(text, elements, i) {
        Some(elem) => return elem.start,
        None => { /* 当前位置按普通字素处理。 */ }
    }
    let Some((prev, g)) = iter.next() else {
        return 0;
    };
    match element_at(text, elements, prev) {
        Some(elem) => return elem.start,
        None => { /* 当前位置按普通字素处理。 */ }
    }
    let target_cls = grapheme_class(g);
    i = prev;
    for (p, g) in iter {
        if element_ending_or_containing(text, elements, i).is_some()
            || element_at(text, elements, p).is_some()
            || grapheme_class(g) != target_cls
        {
            break;
        }
        i = p;
    }
    element_strictly_containing(text, elements, i).map_or(i, |elem| elem.start)
}

fn word_end_step(text: &str, elements: &[TextElement], pos: usize) -> usize {
    let pos = text.floor_char_boundary(pos.min(text.len()));
    if pos >= text.len() {
        return pos;
    }
    let (base, mut iter) = match element_at(text, elements, pos) {
        Some(elem) => {
            let Some(slice) = text.get(elem.end..) else {
                return pos;
            };
            (elem.end, slice.grapheme_indices(true))
        }
        None => {
            let Some(slice) = text.get(pos..) else {
                return pos;
            };
            let mut iter = slice.grapheme_indices(true);
            let Some((_, g0)) = iter.next() else {
                return pos;
            };
            match element_strictly_containing(text, elements, pos + g0.len()) {
                Some(elem) => return elem.start,
                None => { /* 当前位置按普通字素处理。 */ }
            }
            (pos, iter)
        }
    };
    let Some((first_off, first_g)) = iter.find(|&(off, g)| {
        element_at(text, elements, base + off).is_some() || grapheme_class(g) != 0
    }) else {
        return pos;
    };
    let first_abs = base + first_off;
    match element_at(text, elements, first_abs) {
        Some(elem) => return elem.start,
        None => { /* 当前位置按普通字素处理。 */ }
    }
    let target_cls = grapheme_class(first_g);
    let mut last = first_abs;
    for (off, g) in iter {
        let abs = base + off;
        if element_at(text, elements, abs).is_some() || grapheme_class(g) != target_cls {
            break;
        }
        last = abs;
    }
    element_strictly_containing(text, elements, last)
        .map_or(last, |elem| elem.start)
        .max(pos)
}

fn text_object_word(
    text: &str,
    elements: &[TextElement],
    line: Range<usize>,
    cursor: usize,
    around: bool,
) -> Option<Range<usize>> {
    let slice = text.get(line.clone())?;
    if slice.is_empty() {
        return None;
    }
    let rel = cursor
        .saturating_sub(line.start)
        .min(slice.len().saturating_sub(1));
    let probe = text.floor_char_boundary(line.start.saturating_add(rel));
    let (mut start_abs, mut end_abs, cls, scan_start, scan_end) =
        match element_at(text, elements, probe) {
            Some(elem) => {
                let head_start = text
                    .get(..elem.start)
                    .and_then(|head| head.rfind('\n'))
                    .map_or(0, |off| off + 1);
                let tail_end = text
                    .get(elem.end..)
                    .and_then(|rest| rest.find('\n'))
                    .map_or(text.len(), |off| elem.end + off);
                (elem.start, elem.end, 1u8, head_start, tail_end)
            }
            None => {
                let graphemes: Vec<(usize, &str)> = slice.grapheme_indices(true).collect();
                let idx = graphemes
                    .partition_point(|&(off, _)| off <= rel)
                    .saturating_sub(1);
                let &(cur_off, cur_g) = graphemes.get(idx)?;
                let cls = grapheme_class(cur_g);
                let mut start_abs = line.start + cur_off;
                let mut end_abs = start_abs + cur_g.len();
                match first_element_starting_in(text, elements, start_abs, end_abs) {
                    Some(elem_start) => {
                        end_abs = elem_start;
                    }
                    None => { /* 当前位置按普通字素处理。 */ }
                }
                for &(off, g) in graphemes.get(..idx).unwrap_or(&[]).iter().rev() {
                    let abs = line.start + off;
                    if element_ending_or_containing(text, elements, start_abs).is_some()
                        || element_at(text, elements, abs).is_some()
                        || grapheme_class(g) != cls
                    {
                        break;
                    }
                    start_abs = abs;
                }
                for &(off, g) in graphemes.get(idx + 1..).unwrap_or(&[]) {
                    let abs = line.start + off;
                    let next_abs = abs + g.len();
                    if element_at(text, elements, abs).is_some()
                        || first_element_starting_in(text, elements, abs, next_abs).is_some()
                        || grapheme_class(g) != cls
                    {
                        break;
                    }
                    end_abs = next_abs;
                }
                (start_abs, end_abs, cls, line.start, line.end)
            }
        };
    if around {
        let extend_fwd = |from: usize, target_cls: u8| -> usize {
            let mut end = from;
            let Some(tail) = text.get(from..scan_end) else {
                return end;
            };
            for (off, g) in tail.grapheme_indices(true) {
                let abs = from + off;
                let next_abs = abs + g.len();
                if element_at(text, elements, abs).is_some()
                    || first_element_starting_in(text, elements, abs, next_abs).is_some()
                    || grapheme_class(g) != target_cls
                {
                    break;
                }
                end = next_abs;
            }
            end
        };
        let extend_bwd = |from: usize, target_cls: u8| -> usize {
            let mut start = from;
            let Some(head) = text.get(scan_start..from) else {
                return start;
            };
            for (off, g) in head.grapheme_indices(true).rev() {
                let abs = scan_start + off;
                if element_ending_or_containing(text, elements, start).is_some()
                    || element_at(text, elements, abs).is_some()
                    || grapheme_class(g) != target_cls
                {
                    break;
                }
                start = abs;
            }
            start
        };
        if cls == 0 {
            match text
                .get(end_abs..scan_end)
                .and_then(|tail| tail.graphemes(true).next())
            {
                Some(next_g) => match element_at(text, elements, end_abs) {
                    Some(elem) => {
                        end_abs = elem.end;
                    }
                    None => match first_element_starting_in(
                        text,
                        elements,
                        end_abs,
                        end_abs + next_g.len(),
                    ) {
                        Some(elem_start) => {
                            end_abs = elem_start;
                        }
                        None => {
                            end_abs = extend_fwd(end_abs, grapheme_class(next_g));
                        }
                    },
                },
                None => match text
                    .get(scan_start..start_abs)
                    .and_then(|head| head.grapheme_indices(true).next_back())
                {
                    Some((off, prev_g)) => {
                        match element_ending_or_containing(text, elements, start_abs) {
                            Some(elem) => {
                                start_abs = elem.start;
                            }
                            None => match element_at(text, elements, scan_start + off) {
                                Some(elem) => {
                                    start_abs = elem.start;
                                }
                                None => {
                                    start_abs = extend_bwd(start_abs, grapheme_class(prev_g));
                                }
                            },
                        }
                    }
                    None => { /* 保留当前光标位置。 */ }
                },
            }
        } else {
            let orig_end = end_abs;
            end_abs = extend_fwd(end_abs, 0);
            if end_abs == orig_end {
                start_abs = extend_bwd(start_abs, 0);
            }
        }
    }
    Some(start_abs..end_abs)
}

fn text_object_quote(
    text: &str,
    line: Range<usize>,
    cursor: usize,
    quote: char,
    around: bool,
) -> Option<Range<usize>> {
    let slice = text.get(line.clone())?;
    let rel = cursor.saturating_sub(line.start);
    let positions: Vec<usize> = slice
        .char_indices()
        .filter_map(|(idx, ch)| (ch == quote).then_some(idx))
        .collect();
    let pair = positions
        .as_chunks::<2>()
        .0
        .iter()
        .find_map(|&[open, close]| (close >= rel).then_some((open, close)))?;
    let qlen = quote.len_utf8();
    let (start, end) = if around {
        (pair.0, pair.1 + qlen)
    } else {
        (pair.0 + qlen, pair.1)
    };
    Some((line.start + start)..(line.start + end))
}

fn text_object_pair(
    text: &str,
    cursor: usize,
    open_ch: char,
    close_ch: char,
    around: bool,
) -> Option<Range<usize>> {
    let mut depth = 0usize;
    let mut open_pos = None;
    let mut scan = cursor.min(text.len());
    if char_at(text, scan).is_some_and(|(c, _)| c == open_ch) {
        open_pos = Some(scan);
    } else {
        while let Some((prev, ch)) = prev_char_at(text, scan) {
            if ch == close_ch {
                depth += 1;
            } else if ch == open_ch {
                if depth == 0 {
                    open_pos = Some(prev);
                    break;
                }
                depth -= 1;
            }
            scan = prev;
        }
    }
    let open = open_pos?;
    let mut fwd_depth = 0usize;
    let mut close_pos = None;
    let mut i = open + open_ch.len_utf8();
    while let Some((ch, next)) = char_at(text, i) {
        if ch == open_ch {
            fwd_depth += 1;
        } else if ch == close_ch {
            if fwd_depth == 0 {
                close_pos = Some(i);
                break;
            }
            fwd_depth -= 1;
        }
        i = next;
    }
    let close = close_pos?;
    if around {
        Some(open..(close + close_ch.len_utf8()))
    } else {
        Some((open + open_ch.len_utf8())..close)
    }
}

impl TextArea {
    /// Enable or disable prompt Vim modal editing (disabled by default).
    /// Enabling from a disabled state enters [`VimMode::Insert`]; disabling resets to
    /// [`VimMode::Insert`] and clears any Vim pending state or visual selection.
    pub fn set_vim_enabled(&mut self, enabled: bool) {
        let was_enabled = self.vim_state().enabled;
        if was_enabled == enabled {
            return;
        }
        let was_visual = self.vim_state().mode == VimMode::Visual;
        let state = self.vim_state_mut();
        state.enabled = enabled;
        state.mode = VimMode::Insert;
        state.visual_anchor = None;
        state.clear_pending();
        if was_visual {
            self.clear_selection();
        }
    }

    /// Whether prompt Vim modal editing is currently enabled.
    pub fn is_vim_enabled(&self) -> bool {
        self.vim_state().is_enabled()
    }

    /// Current Vim editing mode (always [`VimMode::Insert`] while Vim mode is disabled).
    pub fn vim_mode(&self) -> VimMode {
        self.vim_state().mode()
    }

    /// Whether a Vim operator, numeric count prefix, or multi-key prefix (`g`, `r`, `i`/`a`) is pending.
    pub fn vim_has_pending(&self) -> bool {
        self.vim_state().has_pending()
    }

    /// Whether pressing bare `Esc` will be consumed internally by Vim mode rather than propagating
    /// to host cancel/dismiss handling.
    pub fn vim_consumes_escape(&self) -> bool {
        let state = self.vim_state();
        state.is_enabled() && (state.mode() != VimMode::Normal || state.has_pending())
    }

    /// Transition directly into [`VimMode::Insert`], clearing pending state and any visual selection.
    pub fn enter_vim_insert(&mut self) {
        let was_visual = self.vim_state().mode == VimMode::Visual;
        let state = self.vim_state_mut();
        state.mode = VimMode::Insert;
        state.visual_anchor = None;
        state.clear_pending();
        if was_visual {
            self.clear_selection();
        }
    }

    /// Transition into [`VimMode::Normal`], clearing pending state and clamping the cursor onto the
    /// last grapheme of the current line (stepping left by one grapheme when exiting `Insert` mid-line).
    pub fn enter_vim_normal(&mut self) {
        let prev_mode = self.vim_state().mode;
        let state = self.vim_state_mut();
        state.mode = VimMode::Normal;
        state.visual_anchor = None;
        state.clear_pending();
        if prev_mode == VimMode::Visual {
            self.clear_selection();
        }
        let line = self.vim_line_bounds(self.cursor());
        let target = if prev_mode == VimMode::Insert && self.cursor() > line.start {
            self.vim_step_grapheme_backward(self.cursor())
        } else {
            self.cursor()
        };
        self.set_cursor(self.vim_clamp_to_line(target, line.start, line.end));
    }

    /// Process a key event while Vim mode is active. Returns `false` only when bare `Esc` is pressed
    /// in [`VimMode::Normal`] with no pending operator/prefix/count so callers can propagate it.
    pub(crate) fn handle_vim_key(&mut self, event: KeyEvent) -> bool {
        if event.kind == crossterm::event::KeyEventKind::Release {
            return true;
        }
        match event.code {
            KeyCode::Modifier(_) => true,
            _ => self.apply_vim_key(event),
        }
    }

    fn apply_vim_key(&mut self, event: KeyEvent) -> bool {
        match self.vim_state().mode {
            VimMode::Insert => {
                if is_bare_esc(&event) {
                    self.enter_vim_normal();
                    return true;
                }
                self.input_standard(event);
                true
            }
            VimMode::Normal => self.handle_vim_normal(event),
            VimMode::Visual => self.handle_vim_visual(event),
        }
    }

    pub(crate) fn clamp_cursor_normal(&mut self) {
        let line = self.vim_line_bounds(self.cursor());
        let clamped = self.vim_clamp_to_line(self.cursor(), line.start, line.end);
        self.set_cursor(clamped);
    }

    fn grapheme_col_in_line(&self, line_start: usize, pos: usize) -> usize {
        let mut col = 0usize;
        let mut cur = line_start;
        while cur < pos {
            let next = self.vim_step_grapheme_forward(cur);
            if next <= cur {
                break;
            }
            col += 1;
            cur = next;
        }
        col
    }

    fn move_vertical_logical(
        &mut self,
        down: bool,
        count: usize,
        preserve_col: bool,
    ) -> (usize, Option<usize>) {
        let cur = self.cursor();
        let mut line = self.vim_line_bounds(cur);
        let desired_col = if preserve_col {
            self.vim_preferred_col()
                .unwrap_or_else(|| self.grapheme_col_in_line(line.start, cur))
        } else {
            0
        };
        for _ in 0..count {
            if down {
                if line.end >= self.text().len() {
                    break;
                }
                line = self.vim_line_bounds(line.end + 1);
            } else {
                if line.start == 0 {
                    break;
                }
                line = self.vim_line_bounds(line.start - 1);
            }
        }
        if !preserve_col {
            return (
                first_non_ws_in_line(self.text(), self.elements(), line),
                None,
            );
        }
        let mut pos = line.start;
        for _ in 0..desired_col {
            if pos >= line.end {
                break;
            }
            let next = self.vim_step_grapheme_forward(pos);
            if next <= pos || next > line.end {
                break;
            }
            pos = next;
        }
        (
            self.vim_clamp_to_line(pos, line.start, line.end),
            Some(desired_col),
        )
    }

    fn line_bounds_by_one_based(&self, line_num: usize) -> Range<usize> {
        let target_idx = line_num.saturating_sub(1);
        let mut line = self.vim_line_bounds(0);
        for _ in 0..target_idx {
            if line.end >= self.text().len() {
                break;
            }
            line = self.vim_line_bounds(line.end + 1);
        }
        line
    }

    fn resolve_motion_key(&mut self, event: &KeyEvent) -> Option<Motion> {
        if self.vim_state().pending_key == PendingKey::G {
            self.vim_state_mut().pending_key = PendingKey::None;
            return (plain_char(event) == Some('g')).then(|| {
                Motion::BufferTop(
                    self.vim_state().count.is_some() || self.vim_state().operator_count.is_some(),
                )
            });
        }
        let explicit_count =
            self.vim_state().count.is_some() || self.vim_state().operator_count.is_some();
        if is_ctrl(event, 'u') {
            return Some(Motion::HalfPageUp(explicit_count));
        }
        if is_ctrl(event, 'd') {
            return Some(Motion::HalfPageDown(explicit_count));
        }
        if (event.code == KeyCode::Home && event.modifiers == KeyModifiers::CONTROL)
            || (event.code == KeyCode::Up && event.modifiers == KeyModifiers::SUPER)
        {
            return Some(Motion::BufferTop(explicit_count));
        }
        if (event.code == KeyCode::End && event.modifiers == KeyModifiers::CONTROL)
            || (event.code == KeyCode::Down && event.modifiers == KeyModifiers::SUPER)
        {
            return Some(Motion::BufferBottom(explicit_count));
        }
        if !event
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
        {
            match event.code {
                KeyCode::Left => return Some(Motion::Left),
                KeyCode::Right => return Some(Motion::Right),
                KeyCode::Up => return Some(Motion::Up),
                KeyCode::Down => return Some(Motion::Down),
                KeyCode::Home => return Some(Motion::LineStart),
                KeyCode::End => return Some(Motion::LineEnd),
                _ => { /* 继续识别字符形式的移动命令。 */ }
            }
        }
        match plain_char(event)? {
            'h' => Some(Motion::Left),
            'l' => Some(Motion::Right),
            'k' => Some(Motion::Up),
            'j' => Some(Motion::Down),
            'w' => Some(Motion::WordForward),
            'b' => Some(Motion::WordBackward),
            'e' => Some(Motion::WordEnd),
            '0' => Some(Motion::LineStart),
            '^' => Some(Motion::FirstNonWs),
            '$' => Some(Motion::LineEnd),
            'G' => Some(Motion::BufferBottom(
                self.vim_state().count.is_some() || self.vim_state().operator_count.is_some(),
            )),
            _ => None,
        }
    }

    fn compute_motion_target(&mut self, motion: Motion, count: usize) -> (usize, Option<usize>) {
        let cur = self.cursor();
        let line = self.vim_line_bounds(cur);
        match motion {
            Motion::Left => {
                let mut pos = cur;
                for _ in 0..count {
                    if pos <= line.start {
                        break;
                    }
                    pos = self.vim_step_grapheme_backward(pos).max(line.start);
                }
                (pos, None)
            }
            Motion::Right => {
                let mut pos = cur;
                let max_pos = self.vim_clamp_to_line(line.end, line.start, line.end);
                for _ in 0..count {
                    if pos >= max_pos {
                        break;
                    }
                    pos = self.vim_step_grapheme_forward(pos).min(max_pos);
                }
                (pos, None)
            }
            Motion::Up => self.move_vertical_logical(false, count, true),
            Motion::Down => self.move_vertical_logical(true, count, true),
            Motion::WordForward => {
                let mut pos = cur;
                for _ in 0..count {
                    let next = word_forward_step(self.text(), self.elements(), pos);
                    if next == pos {
                        break;
                    }
                    pos = next;
                }
                let target_line = self.vim_line_bounds(pos);
                (
                    self.vim_clamp_to_line(pos, target_line.start, target_line.end),
                    None,
                )
            }
            Motion::WordBackward => {
                let mut pos = cur;
                for _ in 0..count {
                    let prev = word_backward_step(self.text(), self.elements(), pos);
                    if prev == pos {
                        break;
                    }
                    pos = prev;
                }
                (pos, None)
            }
            Motion::WordEnd => {
                let mut pos = cur;
                for _ in 0..count {
                    let next = word_end_step(self.text(), self.elements(), pos);
                    if next == pos {
                        break;
                    }
                    pos = next;
                }
                let target_line = self.vim_line_bounds(pos);
                (
                    self.vim_clamp_to_line(pos, target_line.start, target_line.end),
                    None,
                )
            }
            Motion::LineStart => (line.start, None),
            Motion::FirstNonWs => (
                first_non_ws_in_line(self.text(), self.elements(), line),
                None,
            ),
            Motion::LineEnd => {
                let mut target_line = line;
                for _ in 0..count.saturating_sub(1) {
                    if target_line.end >= self.text().len() {
                        break;
                    }
                    target_line = self.vim_line_bounds(target_line.end + 1);
                }
                (
                    self.vim_clamp_to_line(target_line.end, target_line.start, target_line.end),
                    None,
                )
            }
            Motion::BufferTop(explicit_count) => {
                let target_line = if explicit_count {
                    self.line_bounds_by_one_based(count)
                } else {
                    self.vim_line_bounds(0)
                };
                (
                    first_non_ws_in_line(self.text(), self.elements(), target_line),
                    None,
                )
            }
            Motion::BufferBottom(explicit_count) => {
                let target_line = if explicit_count {
                    self.line_bounds_by_one_based(count)
                } else {
                    self.vim_line_bounds(self.text().len())
                };
                (
                    first_non_ws_in_line(self.text(), self.elements(), target_line),
                    None,
                )
            }
            Motion::HalfPageUp(explicit_count) => {
                let step = if explicit_count {
                    count
                } else {
                    HALF_PAGE_LINES
                };
                self.move_vertical_logical(false, step, false)
            }
            Motion::HalfPageDown(explicit_count) => {
                let step = if explicit_count {
                    count
                } else {
                    HALF_PAGE_LINES
                };
                self.move_vertical_logical(true, step, false)
            }
        }
    }

    fn apply_charwise_operator(&mut self, op: Operator, raw_range: Range<usize>) {
        if raw_range.start > raw_range.end {
            return;
        }
        let range = if raw_range.is_empty() {
            raw_range
        } else {
            self.vim_expand_to_elements(raw_range)
        };
        let Some(captured) = self.text().get(range.clone()).map(str::to_owned) else {
            return;
        };
        self.vim_state_mut().set_register(captured.clone(), false);
        if !captured.is_empty() {
            self.vim_set_kill_buffer(captured);
        }
        match op {
            Operator::Yank => {
                self.set_cursor(range.start);
                self.clamp_cursor_normal();
            }
            Operator::Delete => {
                if !range.is_empty() {
                    self.replace_range(range.clone(), "");
                }
                self.set_cursor(range.start);
                self.clamp_cursor_normal();
            }
            Operator::Change => {
                if !range.is_empty() {
                    self.replace_range(range.clone(), "");
                }
                self.set_cursor(range.start);
                self.vim_state_mut().mode = VimMode::Insert;
            }
        }
    }

    fn apply_linewise_operator(&mut self, op: Operator, span_start: usize, span_end: usize) {
        let span_end = span_end.min(self.text().len());
        let span_start = span_start.min(span_end);
        let Some(captured) = self.text().get(span_start..span_end).map(str::to_owned) else {
            return;
        };
        self.vim_state_mut().set_register(captured.clone(), true);
        self.vim_set_kill_buffer(captured);
        match op {
            Operator::Yank => {
                if self.cursor() > span_end {
                    let line = self.vim_line_bounds(span_start);
                    self.set_cursor(self.vim_clamp_to_line(span_start, line.start, line.end));
                }
            }
            Operator::Delete => {
                let len = self.text().len();
                let delete_range = if span_end < len {
                    span_start..(span_end + 1)
                } else if span_start > 0 {
                    (span_start - 1)..span_end
                } else {
                    span_start..span_end
                };
                let delete_range = self.vim_expand_to_elements(delete_range);
                let anchor = delete_range.start;
                if !delete_range.is_empty() {
                    self.replace_range(delete_range, "");
                }
                let probe = anchor.min(self.text().len());
                let line = self.vim_line_bounds(probe);
                self.set_cursor(first_non_ws_in_line(self.text(), self.elements(), line));
            }
            Operator::Change => {
                let delete_range = self.vim_expand_to_elements(span_start..span_end);
                let start = delete_range.start;
                if !delete_range.is_empty() {
                    self.replace_range(delete_range, "");
                }
                self.set_cursor(start);
                self.vim_state_mut().mode = VimMode::Insert;
            }
        }
    }

    fn apply_operator_to_lines(&mut self, op: Operator, count: usize) {
        let first = self.vim_line_bounds(self.cursor());
        let mut last = first.clone();
        for _ in 0..count.saturating_sub(1) {
            if last.end >= self.text().len() {
                break;
            }
            last = self.vim_line_bounds(last.end + 1);
        }
        self.apply_linewise_operator(op, first.start, last.end);
    }

    fn apply_operator_motion(&mut self, op: Operator, motion: Motion, count: usize) {
        let start = self.cursor();
        match motion {
            Motion::Up
            | Motion::Down
            | Motion::BufferTop(_)
            | Motion::BufferBottom(_)
            | Motion::HalfPageUp(_)
            | Motion::HalfPageDown(_) => {
                let (dest, _) = self.compute_motion_target(motion, count);
                let first = self.vim_line_bounds(start.min(dest));
                let last = self.vim_line_bounds(start.max(dest));
                self.apply_linewise_operator(op, first.start, last.end);
            }
            Motion::WordForward => {
                let end = word_forward_operator_end(self.text(), self.elements(), start, count, op);
                self.apply_charwise_operator(op, start..end);
            }
            Motion::WordEnd => {
                let (dest, _) = self.compute_motion_target(motion, count);
                if dest < start {
                    return;
                }
                let end = if dest < self.text().len() {
                    self.vim_step_grapheme_forward(dest)
                } else {
                    dest
                };
                self.apply_charwise_operator(op, start..end);
            }
            Motion::LineEnd => {
                let mut target_line = self.vim_line_bounds(start);
                for _ in 0..count.saturating_sub(1) {
                    if target_line.end >= self.text().len() {
                        break;
                    }
                    target_line = self.vim_line_bounds(target_line.end + 1);
                }
                self.apply_charwise_operator(op, start..target_line.end);
            }
            Motion::Right => {
                let line = self.vim_line_bounds(start);
                let mut end = start;
                for _ in 0..count {
                    if end >= line.end {
                        break;
                    }
                    end = self.vim_step_grapheme_forward(end).min(line.end);
                }
                self.apply_charwise_operator(op, start..end);
            }
            Motion::Left | Motion::WordBackward | Motion::LineStart | Motion::FirstNonWs => {
                let (dest, _) = self.compute_motion_target(motion, count);
                self.apply_charwise_operator(op, start.min(dest)..start.max(dest));
            }
        }
    }

    fn apply_replace_char(&mut self, ch: char, count: usize) {
        let start = self.cursor();
        let line = self.vim_line_bounds(start);
        let mut end = start;
        for _ in 0..count {
            if end >= line.end {
                return;
            }
            let next = self.vim_step_grapheme_forward(end);
            if next <= end || next > line.end {
                return;
            }
            end = next;
        }
        let replacement_bytes = count.saturating_mul(ch.len_utf8());
        if replacement_bytes > MAX_REPEAT_BYTES {
            return;
        }
        let mut replacement = String::with_capacity(replacement_bytes);
        for _ in 0..count {
            replacement.push(ch);
        }
        let before_len = self.text().len();
        let removed_len = end - start;
        self.replace_range(start..end, &replacement);
        let inserted_len = self
            .text()
            .len()
            .saturating_add(removed_len)
            .saturating_sub(before_len);
        let inserted_end = (start + inserted_len).min(self.text().len());
        let final_pos = self.vim_step_grapheme_backward(inserted_end).max(start);
        self.set_cursor(final_pos);
    }

    fn apply_paste(&mut self, after: bool, count: usize) {
        let (register, linewise) = {
            let state = self.vim_state();
            if !state.register_populated
                || (!state.register_linewise && state.register.is_empty())
                || count == 0
            {
                return;
            }
            (state.register.clone(), state.register_linewise)
        };
        if linewise {
            let unit = register.len().saturating_add(1).max(1);
            let repeats = count.min((MAX_REPEAT_BYTES / unit).max(1));
            let mut block = String::with_capacity(unit.saturating_mul(repeats));
            for idx in 0..repeats {
                if idx > 0 {
                    block.push('\n');
                }
                block.push_str(&register);
            }
            let line = self.vim_line_bounds(self.cursor());
            if self.text().is_empty() && !register.is_empty() {
                self.replace_range(0..0, &block);
                let target_line = self.vim_line_bounds(0);
                self.set_cursor(first_non_ws_in_line(
                    self.text(),
                    self.elements(),
                    target_line,
                ));
            } else if after {
                let insert_at = line.end;
                let mut payload = String::with_capacity(block.len() + 1);
                payload.push('\n');
                payload.push_str(&block);
                self.replace_range(insert_at..insert_at, &payload);
                let target_line = self.vim_line_bounds((insert_at + 1).min(self.text().len()));
                self.set_cursor(first_non_ws_in_line(
                    self.text(),
                    self.elements(),
                    target_line,
                ));
            } else {
                let insert_at = line.start;
                let mut payload = String::with_capacity(block.len() + 1);
                payload.push_str(&block);
                payload.push('\n');
                self.replace_range(insert_at..insert_at, &payload);
                let target_line = self.vim_line_bounds(insert_at);
                self.set_cursor(first_non_ws_in_line(
                    self.text(),
                    self.elements(),
                    target_line,
                ));
            }
            return;
        }
        let unit = register.len().max(1);
        let repeats = count.min((MAX_REPEAT_BYTES / unit).max(1));
        let payload = if repeats == 1 {
            register
        } else {
            register.repeat(repeats)
        };
        let line = self.vim_line_bounds(self.cursor());
        let insert_at = if after && self.cursor() < line.end {
            self.vim_step_grapheme_forward(self.cursor())
        } else {
            self.cursor()
        };
        let before_len = self.text().len();
        self.replace_range(insert_at..insert_at, &payload);
        let inserted_len = self.text().len().saturating_sub(before_len);
        let inserted_end = (insert_at + inserted_len).min(self.text().len());
        let final_pos = self.vim_step_grapheme_backward(inserted_end).max(insert_at);
        self.set_cursor(final_pos);
        self.clamp_cursor_normal();
    }

    fn apply_join_lines(&mut self, count: usize) {
        let joins = if count <= 2 { 1 } else { count - 1 };
        let mut last_join_cursor = None;
        self.begin_undo_group();
        for _ in 0..joins {
            let line = self.vim_line_bounds(self.cursor());
            if line.end >= self.text().len() {
                break;
            }
            let next_start = line.end + 1;
            let next_line = self.vim_line_bounds(next_start);
            let text = self.text();
            let elements = self.elements();
            let ws_len = text.get(next_line.clone()).map_or(0, |s| {
                s.char_indices()
                    .find(|&(idx, c)| {
                        element_at(text, elements, next_start + idx).is_some()
                            || (c != ' ' && c != '\t')
                    })
                    .map_or(s.len(), |(idx, _)| idx)
            });
            let Some(cur_slice) = text.get(line.clone()) else {
                break;
            };
            let next_trimmed_empty = next_start + ws_len >= next_line.end;
            let need_space = !cur_slice.is_empty()
                && (!cur_slice.ends_with([' ', '\t'])
                    || element_ending_or_containing(text, elements, line.end).is_some())
                && !next_trimmed_empty;
            let sep = if need_space { " " } else { "" };
            self.replace_range(line.end..(next_start + ws_len), sep);
            let join_pos = if need_space {
                line.end
            } else {
                line.end.min(self.text().len())
            };
            self.set_cursor(join_pos);
            last_join_cursor = Some(join_pos);
        }
        self.end_undo_group();
        let Some(pos) = last_join_cursor else { return };

        self.set_cursor(pos);
        self.clamp_cursor_normal();
    }

    fn begin_operator(&mut self, op: Operator) {
        let state = self.vim_state_mut();
        if state.pending_operator == Some(op) {
            let count = state.take_count();
            state.clear_pending();
            self.apply_operator_to_lines(op, count);
        } else if state.pending_operator.is_some() {
            state.clear_pending();
        } else {
            state.operator_count = state.count.take();
            state.pending_operator = Some(op);
            state.pending_key = PendingKey::None;
        }
    }

    fn handle_text_object(&mut self, op: Operator, around: bool, target: char) {
        let cursor = self.cursor();
        let line = self.vim_line_bounds(cursor);
        let range = match target {
            'w' => text_object_word(self.text(), self.elements(), line, cursor, around),
            '"' | '\'' | '`' => text_object_quote(self.text(), line, cursor, target, around),
            '(' | ')' | 'b' => text_object_pair(self.text(), cursor, '(', ')', around),
            '[' | ']' => text_object_pair(self.text(), cursor, '[', ']', around),
            '{' | '}' | 'B' => text_object_pair(self.text(), cursor, '{', '}', around),
            _ => None,
        };
        let Some(range) = range else { return };

        self.apply_charwise_operator(op, range);
    }

    fn handle_vim_normal(&mut self, event: KeyEvent) -> bool {
        if is_bare_esc(&event) {
            if self.vim_state().has_pending() {
                self.vim_state_mut().clear_pending();
                return true;
            }
            return false;
        }

        match self.vim_state().pending_key {
            PendingKey::Replace => {
                let count = self.vim_state_mut().take_count();
                self.vim_state_mut().clear_pending();
                match plain_char(&event) {
                    Some(ch) => {
                        self.apply_replace_char(ch, count);
                    }
                    None => { /* 该按键不提供字符参数。 */ }
                }
                return true;
            }
            PendingKey::TextObject(around) => {
                let op = self.vim_state().pending_operator;
                self.vim_state_mut().clear_pending();
                match (op, plain_char(&event)) {
                    (Some(op), Some(ch)) => {
                        self.handle_text_object(op, around, ch);
                    }
                    (None, _) | (Some(_), None) => { /* 该按键不提供字符参数。 */ }
                }
                return true;
            }
            PendingKey::G => {
                let op = self.vim_state().pending_operator;
                match self.resolve_motion_key(&event) {
                    Some(motion) => {
                        let count = self.vim_state_mut().take_count();
                        self.vim_state_mut().clear_pending();
                        match op {
                            Some(op) => {
                                self.apply_operator_motion(op, motion, count);
                            }
                            None => {
                                let (pos, pref) = self.compute_motion_target(motion, count);
                                self.vim_set_cursor_with_preferred_col(pos, pref);
                            }
                        }
                    }
                    None => {
                        self.vim_state_mut().clear_pending();
                    }
                }
                return true;
            }
            PendingKey::None => { /* 从当前按键开始下一条普通模式命令。 */ }
        }

        match plain_char(&event) {
            Some(ch @ '1'..='9') => {
                self.vim_state_mut().push_digit((ch as u8 - b'0') as usize);
                return true;
            }
            Some(_) | None => { /* 该按键不提供字符参数。 */ }
        }
        if plain_char(&event) == Some('0') && self.vim_state().count.is_some() {
            self.vim_state_mut().push_digit(0);
            return true;
        }

        if plain_char(&event) == Some('g') {
            self.vim_state_mut().pending_key = PendingKey::G;
            return true;
        }

        match self.vim_state().pending_operator {
            Some(op) => {
                match plain_char(&event) {
                    Some('d') => {
                        self.begin_operator(Operator::Delete);
                        return true;
                    }
                    Some('c') => {
                        self.begin_operator(Operator::Change);
                        return true;
                    }
                    Some('y') => {
                        self.begin_operator(Operator::Yank);
                        return true;
                    }
                    Some('i') => {
                        self.vim_state_mut().pending_key = PendingKey::TextObject(false);
                        return true;
                    }
                    Some('a') => {
                        self.vim_state_mut().pending_key = PendingKey::TextObject(true);
                        return true;
                    }
                    Some(_) | None => { /* 继续读取操作符之后的移动命令。 */ }
                }
                match self.resolve_motion_key(&event) {
                    Some(motion) => {
                        let count = self.vim_state_mut().take_count();
                        self.vim_state_mut().clear_pending();
                        self.apply_operator_motion(op, motion, count);
                    }
                    None => {
                        self.vim_state_mut().clear_pending();
                    }
                }
                return true;
            }
            None => { /* 保留当前光标位置。 */ }
        }

        if is_ctrl(&event, 'r') {
            let count = self.vim_state_mut().take_count();
            for _ in 0..count {
                if !self.redo() {
                    break;
                }
            }
            self.clamp_cursor_normal();
            return true;
        }

        match self.resolve_motion_key(&event) {
            Some(motion) => {
                let count = self.vim_state_mut().take_count();
                let (pos, pref) = self.compute_motion_target(motion, count);
                self.vim_set_cursor_with_preferred_col(pos, pref);
                return true;
            }
            None => { /* 继续识别普通模式命令。 */ }
        }

        let Some(ch) = plain_char(&event) else {
            self.vim_state_mut().clear_pending();
            return true;
        };
        match ch {
            'i' => {
                self.vim_state_mut().clear_pending();
                self.vim_state_mut().mode = VimMode::Insert;
            }
            'a' => {
                self.vim_state_mut().clear_pending();
                let line = self.vim_line_bounds(self.cursor());
                if self.cursor() < line.end {
                    let next = self.vim_step_grapheme_forward(self.cursor());
                    self.set_cursor(next);
                }
                self.vim_state_mut().mode = VimMode::Insert;
            }
            'I' => {
                self.vim_state_mut().clear_pending();
                let line = self.vim_line_bounds(self.cursor());
                self.set_cursor(first_non_ws_in_line(self.text(), self.elements(), line));
                self.vim_state_mut().mode = VimMode::Insert;
            }
            'A' => {
                self.vim_state_mut().clear_pending();
                let line = self.vim_line_bounds(self.cursor());
                self.set_cursor(line.end);
                self.vim_state_mut().mode = VimMode::Insert;
            }
            'o' => {
                self.vim_state_mut().clear_pending();
                let line = self.vim_line_bounds(self.cursor());
                self.replace_range(line.end..line.end, "\n");
                self.set_cursor(line.end + 1);
                self.vim_state_mut().mode = VimMode::Insert;
            }
            'O' => {
                self.vim_state_mut().clear_pending();
                let line = self.vim_line_bounds(self.cursor());
                self.replace_range(line.start..line.start, "\n");
                self.set_cursor(line.start);
                self.vim_state_mut().mode = VimMode::Insert;
            }
            'v' => {
                self.vim_state_mut().clear_pending();
                let anchor = self.cursor();
                let state = self.vim_state_mut();
                state.mode = VimMode::Visual;
                state.visual_anchor = Some(anchor);
                self.sync_visual_selection();
            }
            'd' => self.begin_operator(Operator::Delete),
            'c' => self.begin_operator(Operator::Change),
            'y' => self.begin_operator(Operator::Yank),
            'D' => {
                let count = self.vim_state_mut().take_count();
                self.apply_operator_motion(Operator::Delete, Motion::LineEnd, count);
            }
            'C' => {
                let count = self.vim_state_mut().take_count();
                self.apply_operator_motion(Operator::Change, Motion::LineEnd, count);
            }
            'x' => {
                let count = self.vim_state_mut().take_count();
                self.apply_operator_motion(Operator::Delete, Motion::Right, count);
            }
            'X' => {
                let count = self.vim_state_mut().take_count();
                self.apply_operator_motion(Operator::Delete, Motion::Left, count);
            }
            'p' => {
                let count = self.vim_state_mut().take_count();
                self.apply_paste(true, count);
            }
            'P' => {
                let count = self.vim_state_mut().take_count();
                self.apply_paste(false, count);
            }
            'u' => {
                let count = self.vim_state_mut().take_count();
                for _ in 0..count {
                    if !self.undo() {
                        break;
                    }
                }
                self.clamp_cursor_normal();
            }
            'r' => {
                self.vim_state_mut().pending_key = PendingKey::Replace;
            }
            'J' => {
                let count = self.vim_state_mut().take_count();
                self.apply_join_lines(count);
            }
            _ => {
                self.vim_state_mut().clear_pending();
            }
        }
        true
    }

    fn visual_byte_range(&self) -> Range<usize> {
        let len = self.text().len();
        let raw_anchor = self.vim_state().visual_anchor.unwrap_or(self.cursor());
        let anchor = self.vim_floor_char_boundary(raw_anchor);
        let head = self.vim_floor_char_boundary(self.cursor());
        let start = anchor.min(head);
        let end_inclusive = anchor.max(head);
        let end = if end_inclusive < len {
            self.vim_step_grapheme_forward(end_inclusive)
        } else {
            len
        };
        start..end
    }

    fn sync_visual_selection(&mut self) {
        let range = self.visual_byte_range();
        if range.is_empty() {
            self.clear_selection();
        } else {
            self.vim_set_selection(range.start, range.end);
        }
    }

    fn handle_vim_visual(&mut self, event: KeyEvent) -> bool {
        if is_bare_esc(&event) {
            if self.vim_state().has_pending() {
                self.vim_state_mut().clear_pending();
                return true;
            }
            self.enter_vim_normal();
            return true;
        }
        if self.vim_state().pending_key == PendingKey::G {
            match self.resolve_motion_key(&event) {
                Some(motion) => {
                    let count = self.vim_state_mut().take_count();
                    let (pos, pref) = self.compute_motion_target(motion, count);
                    self.vim_set_cursor_with_preferred_col(pos, pref);
                    self.sync_visual_selection();
                }
                None => {
                    self.vim_state_mut().clear_pending();
                }
            }
            return true;
        }
        match plain_char(&event) {
            Some(ch @ '1'..='9') => {
                self.vim_state_mut().push_digit((ch as u8 - b'0') as usize);
                return true;
            }
            Some(_) | None => { /* 该按键不提供字符参数。 */ }
        }
        if plain_char(&event) == Some('0') && self.vim_state().count.is_some() {
            self.vim_state_mut().push_digit(0);
            return true;
        }
        if plain_char(&event) == Some('g') {
            self.vim_state_mut().pending_key = PendingKey::G;
            return true;
        }
        match self.resolve_motion_key(&event) {
            Some(motion) => {
                let count = self.vim_state_mut().take_count();
                let (pos, pref) = self.compute_motion_target(motion, count);
                self.vim_set_cursor_with_preferred_col(pos, pref);
                self.sync_visual_selection();
                return true;
            }
            None => { /* 继续识别普通模式命令。 */ }
        }
        let op = match plain_char(&event) {
            Some('v') => {
                self.enter_vim_normal();
                return true;
            }
            Some('d' | 'x') => Some(Operator::Delete),
            Some('y') => Some(Operator::Yank),
            Some('c') => Some(Operator::Change),
            _ => None,
        };
        match op {
            Some(op) => {
                let range = self.visual_byte_range();
                let state = self.vim_state_mut();
                state.mode = VimMode::Normal;
                state.visual_anchor = None;
                state.clear_pending();
                self.clear_selection();
                self.apply_charwise_operator(op, range);
            }
            None => {
                self.vim_state_mut().clear_pending();
            }
        }
        true
    }
}
