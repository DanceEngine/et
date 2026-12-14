//! 对终端可见文本执行字面量或正则搜索。
// 本文件由 Aelita 从上游终端组件移植并修改，来源与许可见工作区 NOTICE。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueryKind {
    /// Case-insensitive substring (compiled to a regex via `regex::escape`).
    Substring,
    /// User-supplied regex pattern.
    Regex,
}

/// Both substring and regex queries compile to a `regex::Regex`.
/// Matching is smart-case: case-insensitive unless the query contains an uppercase character (Vim `smartcase` / ripgrep `--smart-case`).
#[derive(Debug)]
pub struct TextMatcher {
    regex: regex::Regex,
    query: String,
}

impl TextMatcher {
    /// 小写查询忽略大小写。正则表达式错误交回输入界面展示。
    pub fn new(query: String, kind: QueryKind) -> Result<Self, regex::Error> {
        let smart_ci = !query.chars().any(char::is_uppercase);
        let pattern = match kind {
            QueryKind::Substring => std::borrow::Cow::Owned(regex::escape(&query)),
            QueryKind::Regex => std::borrow::Cow::Borrowed(query.as_str()),
        };
        let regex = regex::RegexBuilder::new(&pattern)
            .case_insensitive(smart_ci)
            .build()?;
        Ok(Self { regex, query })
    }

    /// The raw query string the user typed.
    pub fn query(&self) -> &str {
        &self.query
    }

    /// The compiled regex, for callers that highlight matches.
    pub fn compiled_regex(&self) -> &regex::Regex {
        &self.regex
    }

    pub fn is_match(&self, haystack: &str) -> bool {
        self.regex.is_match(haystack)
    }
}
