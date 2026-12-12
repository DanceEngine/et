//! 零拷贝快路径摘要输出解析清洗、`<analysis>` 剥离、链式 XML 标签中和与退化校验。

use std::borrow::Cow;

use crate::error::CompactionError;

pub const ZERO_WIDTH_SPACE: char = '\u{200b}';
const BOUNDARY_TAG_NAMES: &[&str] = &[
    "summary",
    "analysis",
    "summary_request",
    "conversation_summary",
    "system-reminder",
    "restored-file",
    "restored-artifact",
    "restored-skill",
    "peer-handback",
    "post-compaction-state",
    "tools-used-before-summary",
];

#[derive(Debug, PartialEq, Eq)]
pub struct CleanedSummary {
    pub text: String,
    pub had_summary_tag: bool,
    pub stripped_analysis: bool,
}

#[must_use]
pub fn strip_leading_analysis(raw: &str) -> (&str, bool) {
    let trimmed = raw.trim_start();
    let summary_idx = find_ascii_tag_ignore_case(trimmed, "<summary>", false);
    let open = find_ascii_tag_ignore_case(trimmed, "<analysis>", false);
    let close = find_ascii_tag_ignore_case(trimmed, "</analysis>", false);
    let Some(end) = close else {
        return (trimmed, false);
    };
    let before_summary = summary_idx.is_none_or(|start| end < start);
    let valid = match open {
        Some(start) => start < end && before_summary,
        None => summary_idx.is_some() && before_summary,
    };
    if !valid {
        return (trimmed, false);
    }
    (
        trimmed.split_at(end + "</analysis>".len()).1.trim_start(),
        true,
    )
}

#[must_use]
pub fn extract_outermost_summary(raw: &str) -> Option<&str> {
    let start =
        find_ascii_tag_ignore_case(raw, "<summary>", false)?.saturating_add("<summary>".len());
    let close = find_ascii_tag_ignore_case(raw, "</summary>", true)?;
    (close >= start)
        .then(|| raw.get(start..close).map(str::trim))
        .flatten()
}

#[must_use]
pub fn neutralize_boundary_tags(text: &str) -> Cow<'_, str> {
    if !contains_boundary_tag(text) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len().saturating_add(16));
    let mut rest = text;
    while let Some(lt) = rest.find('<') {
        let (prefix, from_lt) = rest.split_at(lt);
        out.push_str(prefix);
        let Some((closing, tag_len)) = match_boundary_tag_prefix(from_lt) else {
            out.push('<');
            rest = from_lt.split_at(1).1;
            continue;
        };
        let (tag, suffix) = from_lt.split_at(tag_len);
        let (angle, name) = tag.split_at(if closing { 2 } else { 1 });
        out.push_str(angle);
        out.push(ZERO_WIDTH_SPACE);
        out.push_str(name);
        rest = suffix;
    }
    out.push_str(rest);
    Cow::Owned(out)
}

#[must_use]
pub fn collapse_excess_newlines(text: &str) -> Cow<'_, str> {
    let trimmed = text.trim();
    if !trimmed.contains("\n\n\n") {
        return Cow::Borrowed(trimmed);
    }
    let (mut out, mut run) = (String::with_capacity(trimmed.len()), 0_usize);
    for ch in trimmed.chars() {
        if ch == '\n' {
            run = run.saturating_add(1);
            if run <= 2 {
                out.push(ch);
            }
        } else {
            run = 0;
            out.push(ch);
        }
    }
    Cow::Owned(out)
}

pub fn clean_compaction_summary(
    raw: &str,
    min_chars: usize,
) -> Result<CleanedSummary, CompactionError> {
    let (without_analysis, stripped_analysis) = strip_leading_analysis(raw);
    let analysis = find_ascii_tag_ignore_case(without_analysis, "<analysis>", false);
    let start = find_ascii_tag_ignore_case(without_analysis, "<summary>", false);
    if analysis.is_some_and(|open| start.is_none_or(|summary| open < summary)) {
        return Err(CompactionError::InvalidSummary("分析段未正确闭合"));
    }
    let (body, had_summary_tag) = match extract_outermost_summary(without_analysis) {
        Some(inner) => (inner, true),
        None if ["<analysis>", "<summary>", "</summary>"]
            .iter()
            .any(|tag| find_ascii_tag_ignore_case(without_analysis, tag, false).is_some()) =>
        {
            return Err(CompactionError::InvalidSummary("摘要或分析标签未闭合"));
        }
        None => (without_analysis.trim(), false),
    };
    let collapsed = collapse_excess_newlines(body);
    if collapsed.is_empty() {
        return Err(CompactionError::InvalidSummary(
            "compaction summary is empty",
        ));
    }
    if min_chars > 0 && collapsed.chars().nth(min_chars.saturating_sub(1)).is_none() {
        return Err(CompactionError::InvalidSummary(
            "compaction summary shorter than minimum useful threshold",
        ));
    }
    let text = match neutralize_boundary_tags(collapsed.as_ref()) {
        Cow::Borrowed(_) => collapsed.into_owned(),
        Cow::Owned(n) => n,
    };
    Ok(CleanedSummary {
        text,
        had_summary_tag,
        stripped_analysis,
    })
}

fn contains_boundary_tag(mut rest: &str) -> bool {
    while let Some(lt) = rest.find('<') {
        let Some(from_lt) = rest.get(lt..) else {
            break;
        };
        if match_boundary_tag_prefix(from_lt).is_some() {
            return true;
        }
        let Some(next) = from_lt.get(1..) else {
            break;
        };
        rest = next;
    }
    false
}

fn match_boundary_tag_prefix(s: &str) -> Option<(bool, usize)> {
    let (closing, start) = if s.starts_with("</") {
        (true, 2_usize)
    } else if s.starts_with('<') {
        (false, 1_usize)
    } else {
        return None;
    };
    let after = s.get(start..)?;
    for &tag in BOUNDARY_TAG_NAMES {
        if after
            .get(..tag.len())
            .is_some_and(|h| h.eq_ignore_ascii_case(tag))
        {
            let next = start.saturating_add(tag.len());
            if s.get(next..)
                .and_then(|r| r.chars().next())
                .is_some_and(|c| c == '>' || c.is_ascii_whitespace() || c == '/')
            {
                return Some((closing, next));
            }
        }
    }
    None
}

fn find_ascii_tag_ignore_case(haystack: &str, needle: &str, rev: bool) -> Option<usize> {
    let n = needle.len();
    if n == 0 {
        return Some(if rev { haystack.len() } else { 0 });
    }
    if rev {
        let mut limit = haystack.len();
        while let Some(prefix) = haystack.get(..limit) {
            let pos = prefix.rfind('<')?;
            if haystack
                .get(pos..pos.saturating_add(n))
                .is_some_and(|w| w.eq_ignore_ascii_case(needle))
            {
                return Some(pos);
            }
            limit = pos;
        }
    } else {
        let mut offset = 0_usize;
        while let Some(slice) = haystack.get(offset..) {
            let pos = offset.saturating_add(slice.find('<')?);
            if haystack
                .get(pos..pos.saturating_add(n))
                .is_some_and(|w| w.eq_ignore_ascii_case(needle))
            {
                return Some(pos);
            }
            offset = pos.saturating_add(1);
        }
    }
    None
}
