//! 零拷贝快路径摘要输出解析清洗、`<analysis>` 剥离、链式 XML 标签中和与退化校验。

use std::borrow::Cow;

use crate::error::CompactionError;

/// 插入回显 XML 标签的零宽空格，用于阻断链式压缩解析误截断。
pub const ZERO_WIDTH_SPACE: char = '\u{200b}';

/// 需在摘要正文中中和的敏感边界标签名（不含尖括号）。
const BOUNDARY_TAG_NAMES: &[&str] = &[
    "summary",
    "analysis",
    "summary_request",
    "tools-used-before-summary",
];

/// 摘要清洗产物（按 C4 故意不派生 `Clone`）。
#[derive(Debug, PartialEq, Eq)]
pub struct CleanedSummary {
    pub text: String,
    pub had_summary_tag: bool,
    pub stripped_analysis: bool,
}

/// 剥离前导 `<analysis>...</analysis>` 思考草稿块（含无开标签、以 `</analysis>` 结尾且位于 `<summary>` 之前的裸思考块）。
#[must_use]
pub fn strip_leading_analysis(raw: &str) -> (&str, bool) {
    let trimmed = raw.trim_start();
    let summary_idx = find_ascii_tag_ignore_case(trimmed, "<summary>");

    if let Some(open_idx) = find_ascii_tag_ignore_case(trimmed, "<analysis>") {
        if summary_idx.is_some_and(|s_idx| open_idx > s_idx) {
            return (trimmed, false);
        }
        let after_open = open_idx.saturating_add("<analysis>".len());
        let Some(tail_after_open) = trimmed.get(after_open..) else {
            return (trimmed, false);
        };
        let Some(close_rel) = find_ascii_tag_ignore_case(tail_after_open, "</analysis>") else {
            return (trimmed, false);
        };
        let after_close = after_open
            .saturating_add(close_rel)
            .saturating_add("</analysis>".len());
        return match trimmed.get(after_close..) {
            Some(rest) => (rest.trim_start(), true),
            None => ("", true),
        };
    }

    if let Some(close_idx) = find_ascii_tag_ignore_case(trimmed, "</analysis>")
        && summary_idx.is_some_and(|s_idx| close_idx < s_idx)
    {
        let after_close = close_idx.saturating_add("</analysis>".len());
        return match trimmed.get(after_close..) {
            Some(rest) => (rest.trim_start(), true),
            None => ("", true),
        };
    }

    (trimmed, false)
}

/// 提取最外层 `<summary>...</summary>` 内部正文（首开标签至末闭标签）。
#[must_use]
pub fn extract_outermost_summary(raw: &str) -> Option<&str> {
    let open_idx = find_ascii_tag_ignore_case(raw, "<summary>")?;
    let content_start = open_idx.saturating_add("<summary>".len());
    let close_idx = rfind_ascii_tag_ignore_case(raw, "</summary>")?;
    if close_idx < content_start {
        return None;
    }
    raw.get(content_start..close_idx).map(str::trim)
}

/// 中和正文中回显的敏感边界标签，在 `<` 与标签名（或 `</` 与标签名）之间插入 `\u{200b}`。
///
/// 不含敏感边界标签时零堆分配返回 `Cow::Borrowed(text)`。
#[must_use]
pub fn neutralize_boundary_tags(text: &str) -> Cow<'_, str> {
    if !contains_boundary_tag(text) {
        return Cow::Borrowed(text);
    }

    let mut out = String::with_capacity(text.len().saturating_add(16));
    let mut rest = text;

    while let Some(lt_pos) = rest.find('<') {
        if let Some(prefix) = rest.get(..lt_pos) {
            out.push_str(prefix);
        }
        let Some(from_lt) = rest.get(lt_pos..) else {
            break;
        };

        if let Some((is_closing, tag_len)) = match_boundary_tag_prefix(from_lt) {
            if is_closing {
                out.push_str("</");
                out.push(ZERO_WIDTH_SPACE);
                if let Some(tag_body) = from_lt.get(2..tag_len) {
                    out.push_str(tag_body);
                }
            } else {
                out.push('<');
                out.push(ZERO_WIDTH_SPACE);
                if let Some(tag_body) = from_lt.get(1..tag_len) {
                    out.push_str(tag_body);
                }
            }
            let Some(next) = from_lt.get(tag_len..) else {
                return Cow::Owned(out);
            };
            rest = next;
        } else {
            out.push('<');
            let Some(next) = from_lt.get(1..) else {
                return Cow::Owned(out);
            };
            rest = next;
        }
    }

    out.push_str(rest);
    Cow::Owned(out)
}

/// 将连续 3 个及以上换行折叠为双换行并去除首尾空白。
///
/// 无多余连续换行时零堆分配返回 `Cow::Borrowed(trimmed)`。
#[must_use]
pub fn collapse_excess_newlines(text: &str) -> Cow<'_, str> {
    let trimmed = text.trim();
    if !trimmed.contains("\n\n\n") {
        return Cow::Borrowed(trimmed);
    }

    let mut out = String::with_capacity(trimmed.len());
    let mut consecutive_newlines = 0_usize;
    for ch in trimmed.chars() {
        if ch == '\n' {
            consecutive_newlines = consecutive_newlines.saturating_add(1);
            if consecutive_newlines <= 2 {
                out.push(ch);
            }
        } else {
            consecutive_newlines = 0;
            out.push(ch);
        }
    }
    Cow::Owned(out)
}

/// 执行完整摘要清洗流水线：剥离 `<analysis>` → 提取最外层 `<summary>` → 折叠空行 → 最小长度退化校验 → 边界标签中和。
pub fn clean_compaction_summary(
    raw: &str,
    min_chars: usize,
) -> Result<CleanedSummary, CompactionError> {
    let (without_analysis, stripped_analysis) = strip_leading_analysis(raw);
    let (body, had_summary_tag) = match extract_outermost_summary(without_analysis) {
        Some(inner) => (inner, true),
        None => (without_analysis.trim(), false),
    };
    let collapsed = collapse_excess_newlines(body);

    if collapsed.is_empty() {
        return Err(CompactionError::InvalidSummary {
            reason: "compaction summary is empty",
        });
    }
    if min_chars > 0 && collapsed.chars().nth(min_chars.saturating_sub(1)).is_none() {
        return Err(CompactionError::InvalidSummary {
            reason: "compaction summary shorter than minimum useful threshold",
        });
    }

    let text = match neutralize_boundary_tags(collapsed.as_ref()) {
        Cow::Borrowed(_) => collapsed.into_owned(),
        Cow::Owned(neutralized) => neutralized,
    };

    Ok(CleanedSummary {
        text,
        had_summary_tag,
        stripped_analysis,
    })
}

fn contains_boundary_tag(text: &str) -> bool {
    let mut rest = text;
    while let Some(lt_pos) = rest.find('<') {
        let Some(from_lt) = rest.get(lt_pos..) else {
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
    let (is_closing, name_start) = if s.starts_with("</") {
        (true, 2_usize)
    } else if s.starts_with('<') {
        (false, 1_usize)
    } else {
        return None;
    };

    let after = s.get(name_start..)?;
    for &tag in BOUNDARY_TAG_NAMES {
        let Some(head) = after.get(..tag.len()) else {
            continue;
        };
        if !head.eq_ignore_ascii_case(tag) {
            continue;
        }
        let next_pos = name_start.saturating_add(tag.len());
        let Some(after_name) = s.get(next_pos..) else {
            continue;
        };
        if let Some(first_ch) = after_name.chars().next()
            && (first_ch == '>' || first_ch.is_ascii_whitespace() || first_ch == '/')
        {
            return Some((is_closing, next_pos));
        }
    }
    None
}

/// 仅扫描 ASCII `<` 位置进行大小写无关标签正向查找（跳过全部非 `<` 字节）。
fn find_ascii_tag_ignore_case(haystack: &str, needle: &str) -> Option<usize> {
    let n_len = needle.len();
    if n_len == 0 {
        return Some(0);
    }
    let mut offset = 0_usize;
    while let Some(slice) = haystack.get(offset..) {
        let rel = slice.find('<')?;
        let pos = offset.saturating_add(rel);
        let end = pos.saturating_add(n_len);
        if let Some(window) = haystack.get(pos..end)
            && window.eq_ignore_ascii_case(needle)
        {
            return Some(pos);
        }
        offset = pos.saturating_add(1);
    }
    None
}

/// 仅扫描 ASCII `<` 位置进行大小写无关标签反向查找。
fn rfind_ascii_tag_ignore_case(haystack: &str, needle: &str) -> Option<usize> {
    let n_len = needle.len();
    if n_len == 0 {
        return Some(haystack.len());
    }
    let mut limit = haystack.len();
    while let Some(prefix) = haystack.get(..limit) {
        let pos = prefix.rfind('<')?;
        let end = pos.saturating_add(n_len);
        if let Some(window) = haystack.get(pos..end)
            && window.eq_ignore_ascii_case(needle)
        {
            return Some(pos);
        }
        limit = pos;
    }
    None
}
