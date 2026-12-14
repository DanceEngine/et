//! 流式归一化数学定界符，并保留原文行号映射。
// 本文件由 Aelita 从上游终端组件移植并修改，来源与许可见工作区 NOTICE。

use crate::latex::MAX_MATH_SOURCE_LEN;

const ENV_BEGIN: &str = "\\begin{equation}";
const ENV_BEGIN_STARRED: &str = "\\begin{equation*}";
const ENV_END: &str = "\\end{equation}";
const ENV_END_STARRED: &str = "\\end{equation*}";

/// Longest environment token we special-case (`\begin{equation*}`, 17 bytes).
/// Bounds how many trailing bytes a `push` may hold back for a `\begin`/`\end`.
const ENV_TOKENS: [&str; 4] = [ENV_BEGIN, ENV_BEGIN_STARRED, ENV_END, ENV_END_STARRED];

/// 代码围栏的字符与重复次数。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CodeFence {
    ch: u8,
    len: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Normal,
    /// Inside an inline code span opened by a run of `run` backticks.
    InlineCode(usize),
    /// Inside a fenced code block opened by `len` copies of `ch` (`` ` `` or `~`).
    Fenced(CodeFence),
}

/// Streaming, code-aware, escape-aware LaTeX delimiter normalizer.
/// Feed chunks via [`push`](Self::push) and call [`finish`](Self::finish) at end of stream.
/// For a complete string in hand, use [`normalize_latex_delimiters`].
#[derive(Debug, Clone)]
pub struct LatexDelimiterNormalizer {
    state: State,
    /// True when the next byte begins a new line (start of input counts).
    at_line_start: bool,
    /// Raw bytes held back from a previous `push` because they may be the prefix of a construct that needs more input to classify.
    pending: Option<String>,
    /// Number of `'\n'` bytes emitted into normalized output so far.
    norm_line: usize,
    /// Sorted `(norm_line, cumulative_dropped)` entries recording cumulative newlines collapsed through each normalized line by multi-line math joining.
    line_drops: Vec<(usize, usize)>,
}

impl Default for LatexDelimiterNormalizer {
    fn default() -> Self {
        Self::new()
    }
}

impl LatexDelimiterNormalizer {
    pub fn new() -> Self {
        Self {
            state: State::Normal,
            at_line_start: true,
            pending: None,
            norm_line: 0,
            line_drops: Vec::new(),
        }
    }

    /// Reset to the initial state, dropping any held-back bytes.
    pub fn reset(&mut self) {
        self.state = State::Normal;
        self.at_line_start = true;
        self.pending = None;
        self.norm_line = 0;
        self.line_drops.clear();
    }

    pub(crate) fn has_line_drops(&self) -> bool {
        !self.line_drops.is_empty()
    }

    pub(crate) fn normalize_one_shot(text: &str) -> (std::borrow::Cow<'_, str>, Self) {
        let mut nz = Self::new();
        if !text.as_bytes().iter().any(|&b| b == b'\\' || b == b'$') {
            return (std::borrow::Cow::Borrowed(text), nz);
        }
        let (out, consumed) = nz.process(text, true);
        debug_assert_eq!(
            consumed,
            text.len(),
            "one-shot flush must consume all input"
        );
        (std::borrow::Cow::Owned(out), nz)
    }

    fn record_dropped_newlines(&mut self, norm_line: usize, dropped: usize) {
        if dropped == 0 {
            return;
        }
        match self.line_drops.last_mut() {
            Some(last) if last.0 == norm_line => last.1 += dropped,
            last => {
                let prev = last.map_or(0, |l| l.1);
                self.line_drops.push((norm_line, prev + dropped));
            }
        }
    }

    fn record_span_drops(&mut self, span: &str, out: &str, counted_out: &mut usize) {
        let dropped = span.bytes().filter(|&b| b == b'\n').count();
        if dropped > 0 {
            advance_norm_line(out, counted_out, &mut self.norm_line);
            let cur_line = self.norm_line;
            self.record_dropped_newlines(cur_line, dropped);
        }
    }

    /// Map a 0-indexed line number in the normalized output back to its 0-indexed line number in the raw input.
    pub fn raw_line_for(&self, norm_line: usize) -> usize {
        let idx = self
            .line_drops
            .partition_point(|&(line, _)| line < norm_line);
        let extra = idx
            .checked_sub(1)
            .and_then(|i| self.line_drops.get(i))
            .map_or(0, |&(_, total)| total);
        norm_line + extra
    }

    /// Push a raw chunk; returns the finalized normalized prefix.
    ///
    /// A bounded ambiguous suffix may be held back and emitted by a later `push` or by [`finish`](Self::finish).
    pub fn push(&mut self, chunk: &str) -> String {
        if chunk.is_empty() {
            return String::new();
        }
        // 没有未决分隔符时直接借用传入切片。
        let joined = self.pending.take().map(|mut prefix| {
            prefix.push_str(chunk);
            prefix
        });
        let buf = joined.as_deref().unwrap_or(chunk);
        let (out, consumed) = self.process(buf, false);
        self.pending = buf
            .get(consumed..)
            .filter(|rest| !rest.is_empty())
            .map(str::to_owned);
        out
    }

    /// Flush any held-back bytes as literal (end of stream).
    pub fn finish(&mut self) -> String {
        let Some(buf) = self.pending.take() else {
            return String::new();
        };
        let (out, consumed) = self.process(&buf, true);
        debug_assert_eq!(consumed, buf.len(), "final flush must consume all input");
        out
    }

    /// Process `buf` from the start, advancing internal state.
    /// Returns the emitted text and the number of bytes consumed.
    /// Bytes `[consumed..]` are the held-back ambiguous suffix (always empty when `final_flush`).
    fn process(&mut self, buf: &str, final_flush: bool) -> (String, usize) {
        let bytes = buf.as_bytes();
        let n = bytes.len();
        let mut out = String::with_capacity(n + 8);
        let mut counted_out = 0usize;
        let mut i = 0;
        while i < n {
            match self.state {
                State::Normal => {
                    if self.at_line_start {
                        match scan_fence_open(bytes, i, final_flush) {
                            FenceScan::NeedMore => break,
                            FenceScan::Match(FenceMatch { ch, len, end }) => {
                                let Some(s) = buf.get(i..end) else {
                                    break;
                                };
                                out.push_str(s);
                                i = end;
                                self.state = State::Fenced(CodeFence { ch, len });
                                self.at_line_start = false;
                                continue;
                            }
                            FenceScan::No => { /* 继续按正文扫描。 */ }
                        }
                    }
                    let Some(&bi) = bytes.get(i) else {
                        break;
                    };
                    match bi {
                        b'\n' => {
                            out.push('\n');
                            i += 1;
                            self.at_line_start = true;
                        }
                        b'`' => {
                            let run = count_run(bytes, i, b'`');
                            if i + run == n && !final_flush {
                                break; // run may extend; hold it back
                            }
                            let Some(s) = buf.get(i..i + run) else {
                                break;
                            };
                            out.push_str(s);
                            i += run;
                            self.state = State::InlineCode(run);
                            self.at_line_start = false;
                        }
                        b'\\' => {
                            // Every non-`break` arm below advances past a delimiter mid-line, so `at_line_start` is cleared once here
                            // The `break`s (hold-backs) skip the clear and keep `at_line_start` for the retry
                            match classify_backslash(buf, i, final_flush) {
                                Bs::NeedMore => break,
                                Bs::InlineOpen => match find_inline_close(bytes, i, final_flush) {
                                    InlineClose::Found(close) => {
                                        // Trim pulldown's flanking whitespace so `$…$` is accepted
                                        // The custom set (vs `char::is_ascii_whitespace`) exists only to add vertical tab (0x0B)
                                        let Some(raw) = buf.get(i + 2..close) else {
                                            out.push('$');
                                            i += 2;
                                            self.at_line_start = false;
                                            continue;
                                        };
                                        let inner = raw.trim_matches(|c: char| {
                                            c == ' ' || ('\t'..='\r').contains(&c)
                                        });
                                        if inner.is_empty() {
                                            // Empty after trim: a lone `$` keeps the old position-for-position output
                                            // That output is `$<ws>$`, or `$$` when the interior is truly empty
                                            out.push('$');
                                            i += 2;
                                        } else {
                                            // Join interior newlines
                                            // A `$…$` wrapped across source lines could be re-parsed as blocks (setext underlines, list markers)
                                            self.record_span_drops(raw, &out, &mut counted_out);
                                            out.push('$');
                                            push_joined_lines(&mut out, inner);
                                            out.push('$');
                                            i = close + 2;
                                        }
                                    }
                                    // Too far, or unclosed at EOF: lone `$`, no trim.
                                    InlineClose::Unmatched => {
                                        out.push('$');
                                        i += 2;
                                    }
                                    // Hold back from `\(` until the `\)` arrives.
                                    InlineClose::NeedMore => break,
                                },
                                Bs::DisplayOpen(len) => {
                                    match find_display_close(buf, i + len, final_flush) {
                                        DisplayClose::Found(DisplayEnd { close, close_len }) => {
                                            let Some(interior) = buf.get(i + len..close) else {
                                                out.push_str("$$");
                                                i += len;
                                                self.at_line_start = false;
                                                continue;
                                            };
                                            self.record_span_drops(
                                                interior,
                                                &out,
                                                &mut counted_out,
                                            );
                                            emit_display_span(&mut out, interior);
                                            i = close + close_len;
                                        }
                                        // No close in reach: emit the canonical opener alone (the old position-for-position behavior)
                                        // The interior is processed normally
                                        DisplayClose::Unmatched => {
                                            out.push_str("$$");
                                            i += len;
                                        }
                                        // Hold back from the opener until the close (or an abort condition) arrives
                                        DisplayClose::NeedMore => break,
                                    }
                                }
                                Bs::Convert(DelimiterReplacement { to, len }) => {
                                    out.push_str(to);
                                    i += len;
                                }
                                Bs::Literal(len) => {
                                    out.extend(buf.get(i..i + len));
                                    i += len;
                                }
                            }
                            self.at_line_start = false;
                        }
                        b'$' => {
                            let run = count_run(bytes, i, b'$');
                            if run == 1 && i + 1 == n && !final_flush {
                                break; // may become `$$`; hold it back
                            }
                            if run >= 2 {
                                // A display opener is exactly two `$`; any further `$`s are span content for the close-scan
                                // Consuming two (not the whole run) keeps emitted spans fixed points
                                // Output like `$` + `$$…$$` re-tokenizes to the same bytes on a second pass (idempotency)
                                match find_display_close(buf, i + 2, final_flush) {
                                    DisplayClose::Found(DisplayEnd { close, close_len }) => {
                                        let Some(interior) = buf.get(i + 2..close) else {
                                            out.push_str("$$");
                                            i += 2;
                                            self.at_line_start = false;
                                            continue;
                                        };
                                        self.record_span_drops(interior, &out, &mut counted_out);
                                        emit_display_span(&mut out, interior);
                                        i = close + close_len;
                                    }
                                    // No close in reach: `$$` stays literal (pulldown decides), the interior is processed normally
                                    DisplayClose::Unmatched => {
                                        out.push_str("$$");
                                        i += 2;
                                    }
                                    DisplayClose::NeedMore => break,
                                }
                            } else {
                                // Single `$` (inline math / currency) passes through verbatim; pulldown handles it
                                out.push('$');
                                i += 1;
                            }
                            self.at_line_start = false;
                        }
                        b'[' => {
                            match scan_bracket_link(bytes, i, self.at_line_start, final_flush) {
                                LinkScan::Found(end) => {
                                    let Some(s) = buf.get(i..end) else {
                                        break;
                                    };
                                    out.push_str(s);
                                    i = end;
                                    self.at_line_start = false;
                                }
                                LinkScan::Unmatched => {
                                    out.push('[');
                                    i += 1;
                                    self.at_line_start = false;
                                }
                                LinkScan::NeedMore => break,
                            }
                        }
                        b'<' => match scan_autolink(bytes, i, final_flush) {
                            LinkScan::Found(end) => {
                                let Some(s) = buf.get(i..end) else {
                                    break;
                                };
                                out.push_str(s);
                                i = end;
                                self.at_line_start = false;
                            }
                            LinkScan::Unmatched => {
                                out.push('<');
                                i += 1;
                                self.at_line_start = false;
                            }
                            LinkScan::NeedMore => break,
                        },
                        _ => {
                            // Copy a run of ordinary bytes up to the next interesting ASCII byte
                            // Multibyte UTF-8 bytes (0x80 and up) never equal the ASCII delimiters, so they are copied whole and slices stay valid
                            let start = i;
                            while i < n
                                && !bytes
                                    .get(i)
                                    .copied()
                                    .is_some_and(|value| b"\n`\\$[<".contains(&value))
                            {
                                i += 1;
                            }
                            out.extend(buf.get(start..i));
                            self.at_line_start = false;
                        }
                    }
                }
                State::InlineCode(run) => {
                    // Single-line span: copy verbatim until a matching-length backtick run closes it, the line ends, or EOF
                    // An unterminated span reverts to Normal at the newline so later math still converts
                    let start = i;
                    let mut handled = false;
                    while i < n {
                        match bytes.get(i).copied() {
                            Some(b'\n') => {
                                i += 1;
                                out.extend(buf.get(start..i));
                                self.state = State::Normal;
                                self.at_line_start = true;
                                handled = true;
                                break;
                            }
                            Some(b'`') => {
                                let r = count_run(bytes, i, b'`');
                                if i + r == n && !final_flush {
                                    out.extend(buf.get(start..i));
                                    advance_norm_line(&out, &mut counted_out, &mut self.norm_line);
                                    return (out, i); // hold back the trailing run
                                }
                                if r == run {
                                    i += r;
                                    out.extend(buf.get(start..i));
                                    self.state = State::Normal;
                                    self.at_line_start = false;
                                    handled = true;
                                    break;
                                }
                                i += r; // non-matching run is literal content
                            }
                            Some(_) => i += 1,
                            None => break,
                        }
                    }
                    if !handled {
                        out.extend(buf.get(start..i));
                    }
                }
                State::Fenced(CodeFence { ch, len }) => {
                    if self.at_line_start {
                        match scan_fence_close(bytes, i, ch, len, final_flush) {
                            FenceScan::NeedMore => break,
                            FenceScan::Match(FenceMatch { end, .. }) => {
                                let Some(s) = buf.get(i..end) else {
                                    break;
                                };
                                out.push_str(s);
                                i = end;
                                self.state = State::Normal;
                                self.at_line_start = false;
                                continue;
                            }
                            FenceScan::No => { /* 仍在代码围栏内。 */ }
                        }
                    }
                    // Copy the rest of this line verbatim (fenced content).
                    let start = i;
                    while i < n && bytes.get(i) != Some(&b'\n') {
                        i += 1;
                    }
                    if i < n {
                        i += 1; // include the newline
                        self.at_line_start = true;
                    } else {
                        self.at_line_start = false;
                    }
                    out.extend(buf.get(start..i));
                }
            }
        }
        advance_norm_line(&out, &mut counted_out, &mut self.norm_line);
        (out, i)
    }
}

fn advance_norm_line(out: &str, counted_out: &mut usize, norm_line: &mut usize) {
    let Some(added) = out.as_bytes().get(*counted_out..) else {
        return;
    };

    *norm_line += added.iter().filter(|&&b| b == b'\n').count();
    *counted_out = out.len();
}

enum LinkScan {
    Found(usize),
    Unmatched,
    NeedMore,
}

enum BlankCheck {
    Continue,
    Blank,
    NeedMore,
}

fn check_blank_line_after_nl(
    bytes: &[u8],
    start: usize,
    nl_pos: usize,
    final_flush: bool,
) -> BlankCheck {
    let n = bytes.len();
    let mut j = nl_pos + 1;
    while bytes.get(j).is_some_and(|value| b" \t".contains(value)) {
        if j - start > MAX_MATH_SOURCE_LEN {
            return BlankCheck::Blank;
        }
        j += 1;
    }
    if j - start > MAX_MATH_SOURCE_LEN {
        return BlankCheck::Blank;
    }
    if j == n {
        return if final_flush {
            BlankCheck::Continue
        } else {
            BlankCheck::NeedMore
        };
    }
    match bytes.get(j).copied() {
        Some(b'\n') => BlankCheck::Blank,
        Some(b'\r') => match bytes.get(j + 1).copied() {
            None if final_flush => BlankCheck::Continue,
            None => BlankCheck::NeedMore,
            Some(b'\n') => BlankCheck::Blank,
            Some(_) => BlankCheck::Continue,
        },
        _ => BlankCheck::Continue,
    }
}

fn skip_hws_bounded(bytes: &[u8], start: usize, mut k: usize) -> Option<usize> {
    while bytes.get(k).is_some_and(|value| b" \t".contains(value)) {
        if k - start > MAX_MATH_SOURCE_LEN {
            return None;
        }
        k += 1;
    }
    (k - start <= MAX_MATH_SOURCE_LEN).then_some(k)
}

fn scan_angle_dest(bytes: &[u8], start: usize, open_pos: usize, final_flush: bool) -> LinkScan {
    let mut k = open_pos + 1;
    loop {
        if k - start > MAX_MATH_SOURCE_LEN {
            return LinkScan::Unmatched;
        }
        match bytes.get(k).copied() {
            Some(b'\\') => match bytes.get(k + 1).copied() {
                None if final_flush => return LinkScan::Unmatched,
                None => return LinkScan::NeedMore,
                Some(b'\n' | b'\r') => return LinkScan::Unmatched,
                Some(_) => k += 2,
            },
            Some(b'>') => return LinkScan::Found(k + 1),
            Some(b'\n' | b'\r' | b'<') => return LinkScan::Unmatched,
            Some(_) => k += 1,
            None => {
                return if final_flush {
                    LinkScan::Unmatched
                } else {
                    LinkScan::NeedMore
                };
            }
        }
    }
}

fn scan_ref_def_line(
    bytes: &[u8],
    start: usize,
    after_colon: usize,
    final_flush: bool,
) -> LinkScan {
    let n = bytes.len();
    let Some(mut k) = skip_hws_bounded(bytes, start, after_colon) else {
        return LinkScan::Unmatched;
    };
    let Some(&first) = bytes.get(k) else {
        return if final_flush {
            LinkScan::Unmatched
        } else {
            LinkScan::NeedMore
        };
    };
    if b"\n\r".contains(&first) {
        return LinkScan::Unmatched;
    }
    if first == b'<' {
        match scan_angle_dest(bytes, start, k, final_flush) {
            LinkScan::Found(end) => k = end,
            other => return other,
        }
    } else {
        while k < n {
            if k - start > MAX_MATH_SOURCE_LEN {
                return LinkScan::Unmatched;
            }
            match bytes.get(k).copied() {
                Some(b'\\') => match bytes.get(k + 1).copied() {
                    None if final_flush => {
                        k += 1;
                        break;
                    }
                    None => return LinkScan::NeedMore,
                    Some(next) if next > 0x20 && next != 0x7F => k += 2,
                    Some(_) => k += 1,
                },
                Some(b) if b > 0x20 && b != 0x7F => k += 1,
                _ => break,
            }
        }
    }
    let ws_start = k;
    let Some(mut k) = skip_hws_bounded(bytes, start, k) else {
        return LinkScan::Unmatched;
    };
    match bytes.get(k).copied() {
        None if final_flush => LinkScan::Found(k),
        None => LinkScan::NeedMore,
        Some(b'\n' | b'\r') => LinkScan::Found(k),
        Some(open @ (b'"' | b'\'' | b'(')) if k > ws_start => {
            let close = if open == b'(' { b')' } else { open };
            k += 1;
            loop {
                if k - start > MAX_MATH_SOURCE_LEN {
                    return LinkScan::Unmatched;
                }
                match bytes.get(k).copied() {
                    Some(b'\\') => match bytes.get(k + 1).copied() {
                        None if final_flush => return LinkScan::Unmatched,
                        None => return LinkScan::NeedMore,
                        Some(b'\n' | b'\r') => return LinkScan::Unmatched,
                        Some(_) => k += 2,
                    },
                    Some(b) if b == close => {
                        k += 1;
                        break;
                    }
                    Some(b'(') if open == b'(' => return LinkScan::Unmatched,
                    Some(b'\n' | b'\r') => return LinkScan::Unmatched,
                    Some(_) => k += 1,
                    None => {
                        return if final_flush {
                            LinkScan::Unmatched
                        } else {
                            LinkScan::NeedMore
                        };
                    }
                }
            }
            let Some(k) = skip_hws_bounded(bytes, start, k) else {
                return LinkScan::Unmatched;
            };
            match bytes.get(k).copied() {
                None if final_flush => LinkScan::Found(k),
                None => LinkScan::NeedMore,
                Some(b'\n' | b'\r') => LinkScan::Found(k),
                Some(_) => LinkScan::Unmatched,
            }
        }
        Some(_) => LinkScan::Unmatched,
    }
}

/// Bounded, chunk-split-invariant scanner for Markdown links (`[label](dest)`, `[label][ref]`, `[label][]`)
/// and single-line link reference definitions (`[ref]: dest`) so LaTeX delimiter normalization leaves them verbatim.
fn scan_bracket_link(
    bytes: &[u8],
    start: usize,
    at_line_start: bool,
    final_flush: bool,
) -> LinkScan {
    debug_assert_eq!(bytes.get(start).copied(), Some(b'['));
    let n = bytes.len();
    let mut k = start + 1;
    let mut bracket_depth = 1usize;
    while k < n {
        if k - start > MAX_MATH_SOURCE_LEN {
            return LinkScan::Unmatched;
        }
        match bytes.get(k).copied() {
            Some(b'\\') => match bytes.get(k + 1).copied() {
                None => {
                    return if final_flush {
                        LinkScan::Unmatched
                    } else {
                        LinkScan::NeedMore
                    };
                }
                Some(b'\n') => k += 1,
                Some(_) => k += 2,
            },
            Some(b'`') => {
                let run = count_run(bytes, k, b'`');
                if (k + run) - start > MAX_MATH_SOURCE_LEN {
                    return LinkScan::Unmatched;
                }
                if k + run == n && !final_flush {
                    return LinkScan::NeedMore;
                }
                let mut c = k + run;
                let mut resolved = false;
                while c < n {
                    if c - start > MAX_MATH_SOURCE_LEN {
                        return LinkScan::Unmatched;
                    }
                    match bytes.get(c).copied() {
                        Some(b'\n') => {
                            k = c;
                            resolved = true;
                            break;
                        }
                        Some(b'`') => {
                            let r = count_run(bytes, c, b'`');
                            if (c + r) - start > MAX_MATH_SOURCE_LEN {
                                return LinkScan::Unmatched;
                            }
                            if c + r == n && !final_flush {
                                return LinkScan::NeedMore;
                            }
                            if r == run {
                                k = c + r;
                                resolved = true;
                                break;
                            }
                            c += r;
                        }
                        Some(_) => c += 1,
                        None => break,
                    }
                }
                if !resolved {
                    return if final_flush {
                        LinkScan::Unmatched
                    } else {
                        LinkScan::NeedMore
                    };
                }
            }
            Some(b'\n') => match check_blank_line_after_nl(bytes, start, k, final_flush) {
                BlankCheck::Continue => k += 1,
                BlankCheck::Blank => return LinkScan::Unmatched,
                BlankCheck::NeedMore => return LinkScan::NeedMore,
            },
            Some(b'[') => {
                bracket_depth += 1;
                k += 1;
            }
            Some(b']') => {
                bracket_depth -= 1;
                k += 1;
                if bracket_depth == 0 {
                    break;
                }
            }
            Some(_) => k += 1,
            None => break,
        }
    }
    if bracket_depth != 0 {
        return if final_flush {
            LinkScan::Unmatched
        } else {
            LinkScan::NeedMore
        };
    }
    let after_label = k;
    if after_label - start > MAX_MATH_SOURCE_LEN {
        return LinkScan::Unmatched;
    }
    match bytes.get(after_label).copied() {
        None => {
            if final_flush {
                LinkScan::Unmatched
            } else {
                LinkScan::NeedMore
            }
        }
        Some(b'(') => {
            let Some(mut k) = skip_hws_bounded(bytes, start, after_label + 1) else {
                return LinkScan::Unmatched;
            };
            let Some(&first) = bytes.get(k) else {
                return if final_flush {
                    LinkScan::Unmatched
                } else {
                    LinkScan::NeedMore
                };
            };
            if first == b'<' {
                match scan_angle_dest(bytes, start, k, final_flush) {
                    LinkScan::Found(end) => k = end,
                    other => return other,
                }
            }
            let mut paren_depth = 1usize;
            while k < n {
                if k - start > MAX_MATH_SOURCE_LEN {
                    return LinkScan::Unmatched;
                }
                match bytes.get(k).copied() {
                    Some(b'\\') => match bytes.get(k + 1).copied() {
                        None => {
                            return if final_flush {
                                LinkScan::Unmatched
                            } else {
                                LinkScan::NeedMore
                            };
                        }
                        Some(b'\n') => k += 1,
                        Some(_) => k += 2,
                    },
                    Some(b'(') => {
                        paren_depth += 1;
                        k += 1;
                    }
                    Some(b')') => {
                        paren_depth -= 1;
                        k += 1;
                        if paren_depth == 0 {
                            return LinkScan::Found(k);
                        }
                    }
                    Some(b'\n') => match check_blank_line_after_nl(bytes, start, k, final_flush) {
                        BlankCheck::Continue => k += 1,
                        BlankCheck::Blank => return LinkScan::Unmatched,
                        BlankCheck::NeedMore => return LinkScan::NeedMore,
                    },
                    Some(_) => k += 1,
                    None => break,
                }
            }
            if final_flush {
                LinkScan::Unmatched
            } else {
                LinkScan::NeedMore
            }
        }
        Some(b'[') => {
            let mut k = after_label + 1;
            while k < n {
                if k - start > MAX_MATH_SOURCE_LEN {
                    return LinkScan::Unmatched;
                }
                match bytes.get(k).copied() {
                    Some(b'\\') => match bytes.get(k + 1).copied() {
                        None => {
                            return if final_flush {
                                LinkScan::Unmatched
                            } else {
                                LinkScan::NeedMore
                            };
                        }
                        Some(b'\n') => k += 1,
                        Some(_) => k += 2,
                    },
                    Some(b'[') => return LinkScan::Unmatched,
                    Some(b']') => return LinkScan::Found(k + 1),
                    Some(b'\n') => match check_blank_line_after_nl(bytes, start, k, final_flush) {
                        BlankCheck::Continue => k += 1,
                        BlankCheck::Blank => return LinkScan::Unmatched,
                        BlankCheck::NeedMore => return LinkScan::NeedMore,
                    },
                    Some(_) => k += 1,
                    None => break,
                }
            }
            if final_flush {
                LinkScan::Unmatched
            } else {
                LinkScan::NeedMore
            }
        }
        Some(b':') if at_line_start => {
            scan_ref_def_line(bytes, start, after_label + 1, final_flush)
        }
        Some(_) => LinkScan::Unmatched,
    }
}

/// Bounded, chunk-split-invariant scanner for CommonMark URI autolinks (`<scheme:...>`).
fn scan_autolink(bytes: &[u8], start: usize, final_flush: bool) -> LinkScan {
    debug_assert_eq!(bytes.get(start).copied(), Some(b'<'));
    let n = bytes.len();
    let mut k = start + 1;
    let Some(&first) = bytes.get(k) else {
        return if final_flush {
            LinkScan::Unmatched
        } else {
            LinkScan::NeedMore
        };
    };
    if !first.is_ascii_alphabetic() {
        return LinkScan::Unmatched;
    }
    k += 1;
    let mut scheme_len = 1usize;
    loop {
        match bytes.get(k).copied() {
            Some(b':') => {
                if scheme_len < 2 {
                    return LinkScan::Unmatched;
                }
                k += 1;
                break;
            }
            Some(b) if b.is_ascii_alphanumeric() || b"+-.".contains(&b) => {
                scheme_len += 1;
                if scheme_len > 32 {
                    return LinkScan::Unmatched;
                }
                k += 1;
            }
            Some(_) => return LinkScan::Unmatched,
            None => {
                return if final_flush {
                    LinkScan::Unmatched
                } else {
                    LinkScan::NeedMore
                };
            }
        }
    }
    while k < n {
        if k - start > MAX_MATH_SOURCE_LEN {
            return LinkScan::Unmatched;
        }
        match bytes.get(k).copied() {
            Some(b'>') => return LinkScan::Found(k + 1),
            Some(b) if b <= 0x20 || b == 0x7F || b == b'<' => return LinkScan::Unmatched,
            Some(_) => k += 1,
            None => break,
        }
    }
    if final_flush {
        LinkScan::Unmatched
    } else {
        LinkScan::NeedMore
    }
}

/// One-shot normalization, the same as `push(s)` + `finish()`. Used by batch render entries and tests.
pub fn normalize_latex_delimiters(s: &str) -> String {
    let mut nz = LatexDelimiterNormalizer::new();
    let mut out = nz.push(s);
    out.push_str(&nz.finish());
    out
}

fn count_run(bytes: &[u8], start: usize, ch: u8) -> usize {
    let mut j = start;
    while bytes.get(j) == Some(&ch) {
        j += 1;
    }
    j - start
}

/// 当前行的围栏位置。
struct FenceMatch {
    ch: u8,
    len: usize,
    end: usize,
}

/// Result of scanning for a fence open/close marker at a line start.
enum FenceScan {
    /// Marker found; `end` is the index just past the run of fence chars.
    Match(FenceMatch),
    /// Definitely not a fence marker here.
    No,
    /// Not enough input to decide; caller should hold back from the line start.
    NeedMore,
}

/// Scan for an opening fence (`` ``` `` / `~~~`, at least 3 chars) at line start, allowing up to 3 leading spaces.
/// An info string may follow the run.
fn scan_fence_open(bytes: &[u8], i: usize, final_flush: bool) -> FenceScan {
    let n = bytes.len();
    let mut j = i;
    let mut spaces = 0;
    while bytes.get(j) == Some(&b' ') && spaces < 4 {
        spaces += 1;
        j += 1;
    }
    if spaces >= 4 {
        return FenceScan::No; // indented; not treated as a fence opener
    }
    let Some(&ch) = bytes.get(j) else {
        return if final_flush {
            FenceScan::No
        } else {
            FenceScan::NeedMore // 3 or fewer spaces then EOF: a fence may still start
        };
    };
    if ch != b'`' && ch != b'~' {
        return FenceScan::No;
    }
    let run = count_run(bytes, j, ch);
    if j + run == n && !final_flush {
        return FenceScan::NeedMore; // run may extend
    }
    if run < 3 {
        return FenceScan::No; // inline code / stray tildes, not a fence
    }
    FenceScan::Match(FenceMatch {
        ch,
        len: run,
        end: j + run,
    })
}

/// Scan for a closing fence at line start: up to 3 spaces, a run of `ch` at least `len` long, then only whitespace to end of line.
fn scan_fence_close(bytes: &[u8], i: usize, ch: u8, len: usize, final_flush: bool) -> FenceScan {
    let n = bytes.len();
    let mut j = i;
    let mut spaces = 0;
    while bytes.get(j) == Some(&b' ') && spaces < 4 {
        spaces += 1;
        j += 1;
    }
    if spaces >= 4 {
        return FenceScan::No;
    }
    let Some(&bj) = bytes.get(j) else {
        return if final_flush {
            FenceScan::No
        } else {
            FenceScan::NeedMore
        };
    };
    if bj != ch {
        return FenceScan::No;
    }
    let run = count_run(bytes, j, ch);
    if j + run == n && !final_flush {
        return FenceScan::NeedMore; // run may still grow to reach `len`
    }
    if run < len {
        return FenceScan::No;
    }
    // A close line carries no info string: only trailing whitespace allowed.
    let mut k = j + run;
    while bytes.get(k).is_some_and(|value| b" \t".contains(value)) {
        k += 1;
    }
    if k == n {
        return if final_flush {
            FenceScan::Match(FenceMatch {
                ch,
                len: run,
                end: j + run,
            })
        } else {
            FenceScan::NeedMore
        };
    }
    if bytes.get(k) == Some(&b'\n') {
        FenceScan::Match(FenceMatch {
            ch,
            len: run,
            end: j + run,
        })
    } else {
        FenceScan::No // non-whitespace after the run means an info string, so this line is content
    }
}

/// 数学分隔符的替换文本和原文长度。
struct DelimiterReplacement {
    to: &'static str,
    len: usize,
}

/// Classification of a backslash sequence starting at `i` (where `bytes[i]` is `\`).
enum Bs {
    /// Replace `buf[i..i+len]` with `to`.
    Convert(DelimiterReplacement),
    /// An inline math open `\(`: the caller locates the matching `\)` and emits a whitespace-trimmed `$…$` span (see [`find_inline_close`]).
    InlineOpen,
    /// A display math open (`\[` or `\begin{equation[*]}`, `len` bytes).
    /// The caller locates the matching close and emits a line-joined `$$…$$` span (see [`find_display_close`]).
    DisplayOpen(usize),
    /// Emit `buf[i..i+len]` verbatim (consumes the sequence so escape parity holds; e.g. `\\` is consumed as a pair).
    Literal(usize),
    /// Not enough input to classify; hold back from `i`.
    NeedMore,
}

fn classify_backslash(buf: &str, i: usize, final_flush: bool) -> Bs {
    let bytes = buf.as_bytes();
    debug_assert_eq!(bytes.get(i).copied(), Some(b'\\'));
    let Some(&b1) = bytes.get(i + 1) else {
        return if final_flush {
            Bs::Literal(1)
        } else {
            Bs::NeedMore
        };
    };
    match b1 {
        // Escaped backslash: emit the pair so a following `(`/`[` is not read as a delimiter
        // This is the even/odd parity rule, applied incrementally
        b'\\' => Bs::Literal(2),
        // Inline open: the caller scans for the matching `\)` to emit a whitespace-trimmed `$…$`
        // A lone `\)` (unmatched close) still maps to `$` position-for-position
        b'(' => Bs::InlineOpen,
        b')' => Bs::Convert(DelimiterReplacement { to: "$", len: 2 }),
        // Display open: the caller scans for the matching close to emit a line-joined `$$…$$`
        // A lone `\]` (unmatched close) still maps to `$$` position-for-position
        b'[' => Bs::DisplayOpen(2),
        b']' => Bs::Convert(DelimiterReplacement { to: "$$", len: 2 }),
        b'b' | b'e' => match match_env(buf, i, final_flush) {
            // `\begin{equation[*]}` opens a display span; a stray `\end{equation[*]}` still maps to `$$` position-for-position
            EnvScan::Convert(len) => {
                if b1 == b'b' {
                    Bs::DisplayOpen(len)
                } else {
                    Bs::Convert(DelimiterReplacement { to: "$$", len })
                }
            }
            EnvScan::NeedMore => Bs::NeedMore,
            // Not one of our envs (e.g. `\begin{aligned}`): emit just the `\` and let the rest be copied as ordinary text (verbatim).
            EnvScan::No => Bs::Literal(1),
        },
        // `\$`, `\x`, etc: emit the `\`, process the next char normally.
        _ => Bs::Literal(1),
    }
}

/// Outcome of scanning an inline `\(` span for its matching close.
enum InlineClose {
    /// Unescaped `\)` found; `close` is the byte index of its backslash.
    Found(usize),
    /// No usable close: either none within the look-ahead cap, or the open is still unclosed at end of stream.
    /// The caller emits a lone `$` (no trim), reproducing the old position-for-position behavior.
    Unmatched,
    /// Buffer ends within the cap without a close and more input may still arrive; the caller holds back from the open until the `\)` shows up.
    NeedMore,
}

/// Scan for the unescaped `\)` closing an inline `\(` at `open` (`bytes[open..open + 2] == b"\\("`).
/// The inner length is bounded by [`MAX_MATH_SOURCE_LEN`] (the converter's own input cap) so an unclosed `\(` cannot stall the stream.
/// Mirrors [`classify_backslash`]'s `final_flush`: at end of stream an unfound close resolves to `Unmatched` instead of `NeedMore`.
fn find_inline_close(bytes: &[u8], open: usize, final_flush: bool) -> InlineClose {
    debug_assert!(
        bytes.get(open) == Some(&b'\\') && bytes.get(open + 1) == Some(&b'('),
        "find_inline_close must start at a `\\(`"
    );
    let n = bytes.len();
    let mut k = open + 2;
    while k < n {
        // A close at `k` would give inner `buf[open + 2..k]`; stop once that would exceed what `latex_to_unicode_inline` accepts
        if k - (open + 2) > MAX_MATH_SOURCE_LEN {
            return InlineClose::Unmatched;
        }
        if bytes.get(k) == Some(&b'\\') {
            match bytes.get(k + 1) {
                None => break, // trailing `\`: need the next byte to classify
                Some(b')') => return InlineClose::Found(k),
                Some(_) => k += 2, // `\\` pair or `\x` escape: skip both bytes
            }
        } else {
            k += 1;
        }
    }
    // End of buffer within the cap (or a trailing `\`): unclosed at EOF emits a lone `$`; otherwise hold back for more input
    if final_flush {
        InlineClose::Unmatched
    } else {
        InlineClose::NeedMore
    }
}

/// 块公式的结束位置和闭合标记长度。
struct DisplayEnd {
    close: usize,
    close_len: usize,
}

/// Outcome of scanning a display span (opened by `\[`, `$$`, or `\begin{equation[*]}`) for its close.
enum DisplayClose {
    /// Close token found; `close` is its byte index, `close_len` its length.
    Found(DisplayEnd),
    /// No usable close: past the look-ahead cap, aborted at a blank line or a blockquote marker, or unclosed at end of stream.
    /// The caller emits the canonical `$$` opener alone (the old position-for-position behavior).
    Unmatched,
    /// Buffer ends without a decision and more input may still arrive; the caller holds back from the opener.
    NeedMore,
}

/// Scan for the token closing a display span whose content starts at `content_start`.
/// The scan is bounded by [`MAX_MATH_SOURCE_LEN`] relative to `content_start` (so the Found/Unmatched decision is split-invariant).
/// a blank line: a paragraph break means the opener was almost certainly not math. Two stray `$$` must not fuse across paragraphs; a line starting with `>`: blockquoted display math carries `>` markers that would otherwise be joined into the span as literal content. Pulldown handles the quoted multi-line span itself after stripping the markers.
fn find_display_close(buf: &str, content_start: usize, final_flush: bool) -> DisplayClose {
    let bytes = buf.as_bytes();
    let n = bytes.len();
    let mut k = content_start;
    while k < n {
        if k - content_start > MAX_MATH_SOURCE_LEN {
            return DisplayClose::Unmatched;
        }
        match bytes.get(k).copied() {
            Some(b'\\') => match bytes.get(k + 1) {
                None => break, // trailing `\`: need the next byte to classify
                Some(&b']') => {
                    return DisplayClose::Found(DisplayEnd {
                        close: k,
                        close_len: 2,
                    });
                }
                Some(&b'e') => {
                    // `\end{equation}` / `\end{equation*}` closes the span.
                    let Some(rest) = buf.get(k..) else {
                        break;
                    };
                    let mut matched = None;
                    let mut could_extend = false;
                    for tok in [ENV_END, ENV_END_STARRED] {
                        if rest.len() >= tok.len() {
                            if rest.starts_with(tok) {
                                matched =
                                    Some(matched.map_or(tok.len(), |m: usize| m.max(tok.len())));
                            }
                        } else if tok.starts_with(rest) {
                            could_extend = true;
                        }
                    }
                    match matched {
                        Some(close_len) => {
                            return DisplayClose::Found(DisplayEnd {
                                close: k,
                                close_len,
                            });
                        }
                        None => { /* 保留未闭合的定界符。 */ }
                    }
                    if could_extend && !final_flush {
                        return DisplayClose::NeedMore;
                    }
                    k += 2; // `\e…` of something else: span content
                }
                Some(_) => k += 2, // `\\` pair or `\x` escape: span content
            },
            Some(b'$') => {
                let run = count_run(bytes, k, b'$');
                if run >= 2 {
                    return DisplayClose::Found(DisplayEnd {
                        close: k,
                        close_len: 2,
                    });
                }
                if k + run == n && !final_flush {
                    return DisplayClose::NeedMore; // lone `$` at end of buffer may extend
                }
                k += run;
            }
            Some(b'\n') => {
                // Look at the next line's start: a blank line or `>` marker aborts the span (see doc comment)
                let mut j = k + 1;
                while bytes.get(j).is_some_and(|value| b" \t".contains(value)) {
                    j += 1;
                }
                if j == n {
                    break; // need the next line's first byte to decide
                }
                if bytes.get(j).is_some_and(|value| b"\n>".contains(value)) {
                    return DisplayClose::Unmatched;
                }
                k += 1;
            }
            Some(_) => k += 1,
            None => break,
        }
    }
    if final_flush {
        DisplayClose::Unmatched
    } else {
        DisplayClose::NeedMore
    }
}

/// Emit `interior` as a canonical `$$…$$` span.
/// Single-line interiors pass through byte-for-byte, keeping the pass idempotent.
/// Multi-line interiors are trimmed and joined with spaces so CommonMark blocks cannot split the span; TeX treats the newlines as spaces.
fn emit_display_span(out: &mut String, interior: &str) {
    out.push_str("$$");
    push_joined_lines(out, interior);
    out.push_str("$$");
}

/// Push `text` onto `out`; multi-line text has each line trimmed and the non-empty ones joined with single spaces.
/// Single-line text is pushed verbatim.
fn push_joined_lines(out: &mut String, text: &str) {
    if !text.contains('\n') {
        out.push_str(text);
        return;
    }
    let mut first = true;
    for line in text.lines() {
        let trimmed = line.trim_matches([' ', '\t', '\r']);
        if trimmed.is_empty() {
            continue;
        }
        if !first {
            out.push(' ');
        }
        out.push_str(trimmed);
        first = false;
    }
}

enum EnvScan {
    Convert(usize),
    No,
    NeedMore,
}

/// Match `\begin{equation}` / `\end{equation}` (and starred variants) at `i`.
fn match_env(buf: &str, i: usize, final_flush: bool) -> EnvScan {
    let Some(rest) = buf.get(i..) else {
        return EnvScan::No;
    };
    let mut best: Option<usize> = None;
    let mut could_extend = false;
    for tok in ENV_TOKENS {
        if rest.len() >= tok.len() {
            if rest.starts_with(tok) {
                best = Some(best.map_or(tok.len(), |b: usize| b.max(tok.len())));
            }
        } else if tok.starts_with(rest) {
            could_extend = true;
        }
    }
    match best {
        Some(len) => {
            // `\begin{equation}` is not a prefix of `\begin{equation*}` (char 16 is `}` vs `*`), so the longest full match is unambiguous
            return EnvScan::Convert(len);
        }
        None => { /* 保留未闭合的定界符。 */ }
    }
    if could_extend && !final_flush {
        return EnvScan::NeedMore;
    }
    EnvScan::No
}
