//! 统一解析选项、双波浪线删除标记和引用链接的源位置。
// 本文件由 Aelita 从上游终端组件移植并修改，来源与许可见工作区 NOTICE。

#![deny(clippy::indexing_slicing)]

use pulldown_cmark::{Event, LinkType, Options, Parser, Tag, TagEnd};
use std::ops::Range;

/// With `ENABLE_STRIKETHROUGH`, pulldown treats both `~~…~~` and single-`~` pairs as strike.
/// Callers must consume events via [`offset_events`] so only double-tilde strikethrough is retained.
pub fn parser_options() -> Options {
    Options::ENABLE_GFM
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_MATH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_TABLES
}

///
/// Prefer this over `Parser::new_ext(...).into_offset_iter()` so analysis and rendering agree on what counts as strikethrough.
pub fn offset_events(text: &str) -> impl Iterator<Item = (Event<'_>, Range<usize>)> + '_ {
    DoubleTildeOnlyStrike {
        text,
        events: Parser::new_ext(text, parser_options()).into_offset_iter(),
    }
}

/// Filter with no pairing stack: pulldown gives Start and End the same byte span, so each is classified by whether that span opens with `~~`.
/// A single-tilde Start or End becomes its `~` delimiter as a `Text` event, since pulldown emits no separate delimiter events.
struct DoubleTildeOnlyStrike<'a, I> {
    text: &'a str,
    events: I,
}

/// True when the strike span at `range.start` is the double-tilde form.
fn is_double_tilde_strike(text: &str, range: &Range<usize>) -> bool {
    text.get(range.start..).is_some_and(|s| s.starts_with("~~"))
}

/// 单个波浪号按普通文本输出，源范围只覆盖相应的起始或结束定界符。
fn strike_delim_text(range: Range<usize>, opening: bool) -> (Event<'static>, Range<usize>) {
    let start = if opening { range.start } else { range.end - 1 };
    (Event::Text("~".into()), start..start + 1)
}

impl<'a, I> Iterator for DoubleTildeOnlyStrike<'a, I>
where
    I: Iterator<Item = (Event<'a>, Range<usize>)>,
{
    type Item = (Event<'a>, Range<usize>);

    fn next(&mut self) -> Option<Self::Item> {
        let (event, range) = self.events.next()?;
        match &event {
            Event::Start(Tag::Strikethrough) if !is_double_tilde_strike(self.text, &range) => {
                Some(strike_delim_text(range, true))
            }
            Event::End(TagEnd::Strikethrough) if !is_double_tilde_strike(self.text, &range) => {
                Some(strike_delim_text(range, false))
            }
            _ => Some((event, range)),
        }
    }
}

fn count_backtick_run(bytes: &[u8], start: usize) -> usize {
    let mut j = start;
    while bytes.get(j) == Some(&b'`') {
        j += 1;
    }
    j - start
}

/// Return the byte index of the `]` matching the `[` at `open_bracket`, respecting backslash
/// escapes, nested square brackets, and fenced inline-code backtick runs.
pub fn find_closing_bracket(bytes: &[u8], open_bracket: usize) -> Option<usize> {
    if bytes.get(open_bracket) != Some(&b'[') {
        return None;
    }
    let n = bytes.len();
    let mut k = open_bracket + 1;
    let mut depth = 1usize;
    let mut unmatched_runs = 0u64;
    while k < n {
        match bytes.get(k).copied() {
            Some(b'\\') => {
                if k + 1 >= n {
                    break;
                }
                k += 2;
            }
            Some(b'`') => {
                let run = count_backtick_run(bytes, k);
                let bit = if (1..=64).contains(&run) {
                    1u64 << (run - 1)
                } else {
                    0
                };
                if unmatched_runs & bit != 0 {
                    k += run;
                    continue;
                }
                let mut c = k + run;
                let mut closed = None;
                while c < n {
                    if bytes.get(c) == Some(&b'`') {
                        let r = count_backtick_run(bytes, c);
                        if r == run {
                            closed = Some(c + r);
                            break;
                        }
                        c += r;
                    } else {
                        c += 1;
                    }
                }
                match closed {
                    Some(end) => {
                        k = end;
                    }
                    None => {
                        unmatched_runs |= bit;
                        k += run;
                    }
                }
            }
            Some(b'[') => {
                depth += 1;
                k += 1;
            }
            Some(b']') => {
                depth -= 1;
                if depth == 0 {
                    return Some(k);
                }
                k += 1;
            }
            Some(_) => k += 1,
            None => break,
        }
    }
    None
}

fn needs_angle_brackets(dest: &str) -> bool {
    if dest.is_empty() {
        return false;
    }
    let mut paren_depth = 0usize;
    let bytes = dest.as_bytes();
    let mut i = 0;
    while let Some(&b) = bytes.get(i) {
        if b <= 0x20 || b == 0x7F || b == b'<' || b == b'>' {
            return true;
        }
        if b == b'\\' {
            i += 2;
            continue;
        }
        if b == b'(' {
            paren_depth += 1;
        } else if b == b')' {
            let Some(next) = paren_depth.checked_sub(1) else {
                return true;
            };
            paren_depth = next;
        }
        i += 1;
    }
    paren_depth != 0
}

fn push_inline_link_dest(out: &mut String, dest: &str) {
    if !needs_angle_brackets(dest) {
        out.push_str(dest);
        return;
    }
    out.reserve(dest.len() + 2);
    out.push('<');
    for ch in dest.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '<' => out.push_str("\\<"),
            '>' => out.push_str("\\>"),
            '\n' => out.push_str("%0A"),
            '\r' => out.push_str("%0D"),
            _ => out.push(ch),
        }
    }
    out.push('>');
}

fn strip_leading_bq_line(mut s: &str) -> &str {
    loop {
        let trimmed = s.trim_start_matches(' ');
        let spaces = s.len() - trimmed.len();
        if spaces > 3 {
            return s;
        }
        let Some(rest) = trimmed.strip_prefix('>') else {
            return s;
        };
        s = rest.strip_prefix(' ').unwrap_or(rest);
    }
}

fn append_ref_def(out: &mut String, def_src: &str) {
    let Some(first_line) = def_src.lines().next() else {
        return;
    };
    let quoted = strip_leading_bq_line(first_line).len() != first_line.len();
    if quoted {
        for line in def_src.lines() {
            out.push_str(strip_leading_bq_line(line));
            out.push('\n');
        }
    } else {
        out.push_str(def_src);
        if !def_src.ends_with('\n') {
            out.push('\n');
        }
    }
}

/// Rewrite Markdown reference-style links and images (`[text][ref]`, `[text][]`, `[text]`) inside `fragment`
/// into self-contained inline syntax (`[text](url)` or `[text](url "title")`) using the link reference
/// definitions present in `full_markdown`.
/// Code blocks, inline code spans, already-inline links, and undefined bracketed text are left unchanged.
pub fn inline_reference_links(full_markdown: &str, fragment: &str) -> String {
    if !fragment.as_bytes().contains(&b'[') || !full_markdown.contains("]:") {
        return fragment.to_string();
    }
    let mut def_spans: Vec<Range<usize>> = {
        let defs_parser = Parser::new_ext(full_markdown, parser_options());
        let defs = defs_parser.reference_definitions();
        if defs.iter().next().is_none() {
            return fragment.to_string();
        }
        defs.iter().map(|(_, def)| def.span.clone()).collect()
    };
    def_spans.sort_by_key(|r| r.start);

    let fragment_len = fragment.len();
    let defs_len: usize = def_spans.iter().map(|r| r.len() + 1).sum();
    let mut combined = String::with_capacity(fragment_len + 2 + defs_len);
    combined.push_str(fragment);
    combined.push_str("\n\n");
    for span in def_spans {
        let Some(def_src) = full_markdown.get(span) else {
            continue;
        };

        append_ref_def(&mut combined, def_src);
    }

    let mut out: Option<String> = None;
    let mut last_edit_end = 0usize;
    for (event, event_range) in Parser::new_ext(&combined, parser_options()).into_offset_iter() {
        if event_range.end > fragment_len || event_range.start < last_edit_end {
            continue;
        }
        let (is_image, link_type, dest_url, title) = match &event {
            Event::Start(Tag::Link {
                link_type,
                dest_url,
                title,
                ..
            }) => (false, *link_type, dest_url.as_ref(), title.as_ref()),
            Event::Start(Tag::Image {
                link_type,
                dest_url,
                title,
                ..
            }) => (true, *link_type, dest_url.as_ref(), title.as_ref()),
            _ => continue,
        };
        if ![LinkType::Reference, LinkType::Collapsed, LinkType::Shortcut].contains(&link_type) {
            continue;
        }
        let Some(src) = fragment.get(event_range.clone()) else {
            continue;
        };
        let open_idx = usize::from(is_image);
        let Some(close_idx) = find_closing_bracket(src.as_bytes(), open_idx) else {
            continue;
        };
        let Some(label) = src.get(open_idx..=close_idx) else {
            continue;
        };
        let buf = out.get_or_insert_with(|| String::with_capacity(fragment_len));
        buf.extend(fragment.get(last_edit_end..event_range.start));
        if is_image {
            buf.push('!');
        }
        buf.push_str(label);
        buf.push('(');
        push_inline_link_dest(buf, dest_url);
        if !title.is_empty() {
            buf.push_str(" \"");
            for ch in title.chars() {
                match ch {
                    '\\' => buf.push_str("\\\\"),
                    '"' => buf.push_str("\\\""),
                    _ => buf.push(ch),
                }
            }
            buf.push('"');
        }
        buf.push(')');
        last_edit_end = event_range.end;
    }

    match out {
        None => fragment.to_string(),
        Some(mut out) => {
            out.extend(fragment.get(last_edit_end..));
            out
        }
    }
}
