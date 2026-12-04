//! Tool Search 查询解析、防 DoS 裁剪与标识符零拷贝切词。

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;

/// 内置检索元工具线名称。
pub const TOOL_SEARCH_NAME: &str = "tool_search";
/// 内置延迟工具代理调用元工具线名称。
pub const USE_TOOL_NAME: &str = "use_tool";

/// 防 DoS 硬上限（对齐 Claude Code `boundToolSearchQuery`）。
pub const MAX_QUERY_CHARS: usize = 16_384;
pub const MAX_SELECT_NAMES: usize = 64;
pub const MAX_QUERY_TERMS: usize = 32;
pub const DEFAULT_MAX_RESULTS: usize = 5;
pub const HARD_MAX_RESULTS: usize = 20;

const fn default_max_results() -> usize {
    DEFAULT_MAX_RESULTS
}

/// `tool_search` 元工具强类型输入。
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ToolSearchQuery {
    /// 支持 `"select:<name1>,<name2>"` 精确选择、`"mcp__<prefix>"` 前缀筛选或关键词查询（`+term` 为必选词）。
    pub query: String,
    /// 最大返回条数（默认 `DEFAULT_MAX_RESULTS = 5`，上限 `HARD_MAX_RESULTS = 20`）。
    #[serde(default = "default_max_results")]
    pub max_results: usize,
}

impl ToolSearchQuery {
    #[must_use]
    pub fn new(query: impl Into<String>) -> Self {
        Self {
            query: query.into(),
            max_results: DEFAULT_MAX_RESULTS,
        }
    }

    #[must_use]
    pub fn with_limit(query: impl Into<String>, max_results: usize) -> Self {
        Self {
            query: query.into(),
            max_results: max_results.clamp(1, HARD_MAX_RESULTS),
        }
    }

    #[must_use]
    pub fn effective_limit(&self) -> usize {
        self.max_results.clamp(1, HARD_MAX_RESULTS)
    }
}

/// 单条检索命中结果（8 字节 `Copy`）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ToolSearchHit {
    pub tool_index: u32,
    pub score: f32,
}

/// 零拷贝查询解析形态（全部借用自原始 `query: &str`）。
#[derive(Debug, PartialEq, Eq)]
pub enum ParsedQuery<'a> {
    Select(SmallVec<[&'a str; 8]>),
    Prefix(&'a str),
    Keywords {
        required: SmallVec<[&'a str; 4]>,
        optional: SmallVec<[&'a str; 8]>,
    },
}

/// 安全截断至不超过 `MAX_QUERY_CHARS` 字节且对齐 UTF-8 字符边界。
#[must_use]
pub fn bound_query_slice(raw: &str) -> &str {
    let trimmed = raw.trim();
    if trimmed.len() <= MAX_QUERY_CHARS {
        return trimmed;
    }
    let end = trimmed.floor_char_boundary(MAX_QUERY_CHARS);
    match trimmed.get(..end) {
        Some(slice) => slice,
        None => trimmed,
    }
}

/// 解析查询语句（零字符串堆分配）。
#[must_use]
pub fn parse_query(raw: &str) -> ParsedQuery<'_> {
    let bounded = bound_query_slice(raw);
    if let Some(rest) = strip_select_prefix(bounded) {
        let mut names = SmallVec::new();
        for part in rest.split(',') {
            let item = part.trim();
            if !item.is_empty() {
                names.push(item);
                if names.len() >= MAX_SELECT_NAMES {
                    break;
                }
            }
        }
        return ParsedQuery::Select(names);
    }

    if bounded.starts_with("mcp__") && bounded.len() > 5 && !bounded.contains(char::is_whitespace) {
        return ParsedQuery::Prefix(bounded);
    }

    let mut required = SmallVec::new();
    let mut optional = SmallVec::new();
    let mut total = 0usize;

    for token in bounded.split_whitespace() {
        if total >= MAX_QUERY_TERMS {
            break;
        }
        if let Some(req) = token.strip_prefix('+') {
            if !req.is_empty() {
                required.push(req);
                total += 1;
            }
        } else if !token.is_empty() {
            optional.push(token);
            total += 1;
        }
    }

    ParsedQuery::Keywords { required, optional }
}

fn strip_select_prefix(s: &str) -> Option<&str> {
    let prefix = s.get(..7)?;
    if prefix.eq_ignore_ascii_case("select:") {
        s.get(7..)
    } else {
        None
    }
}

/// 按 `__`、`_`、`-`、空白、标点及 `camelCase` 边界切分标识符词项，回调输出零拷贝切片。
pub fn split_identifier_tokens<'a>(input: &'a str, mut on_token: impl FnMut(&'a str)) {
    let bytes = input.as_bytes();
    let mut start: Option<usize> = None;
    let mut prev_lower = false;

    for (idx, ch) in input.char_indices() {
        if ch.is_alphanumeric() {
            let is_upper = ch.is_ascii_uppercase();
            if let Some(s) = start {
                if prev_lower && is_upper {
                    if let Some(tok) = input.get(s..idx)
                        && !tok.is_empty()
                    {
                        on_token(tok);
                    }
                    start = Some(idx);
                }
            } else {
                start = Some(idx);
            }
            prev_lower = ch.is_ascii_lowercase() || ch.is_ascii_digit();
        } else {
            if let Some(s) = start.take()
                && let Some(tok) = input.get(s..idx)
                && !tok.is_empty()
            {
                on_token(tok);
            }
            prev_lower = false;
        }
    }

    if let Some(s) = start
        && let Some(tok) = input.get(s..bytes.len())
        && !tok.is_empty()
    {
        on_token(tok);
    }
}
