//! Tool Search 查询解析、防 DoS 裁剪与标识符零拷贝切词。

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;

use crate::semantic::split_multilingual_tokens;

pub const TOOL_SEARCH_NAME: &str = "tool_search";
pub const USE_TOOL_NAME: &str = "use_tool";
pub const MAX_QUERY_CHARS: usize = 16_384;
pub const MAX_SELECT_NAMES: usize = 64;
pub const MAX_QUERY_TERMS: usize = 32;
pub const DEFAULT_MAX_RESULTS: usize = 5;
pub const HARD_MAX_RESULTS: usize = 20;

const fn default_max_results() -> usize {
    DEFAULT_MAX_RESULTS
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ToolSearchQuery {
    pub query: String,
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

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ToolSearchHit {
    pub tool_index: u32,
    pub score: f32,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ParsedQuery<'a> {
    Select(SmallVec<[&'a str; 8]>),
    Prefix(&'a str),
    Keywords {
        required: SmallVec<[&'a str; 4]>,
        optional: SmallVec<[&'a str; 8]>,
    },
}

#[must_use]
pub fn bound_query_slice(raw: &str) -> &str {
    let trimmed = raw.trim();
    if trimmed.len() <= MAX_QUERY_CHARS {
        return trimmed;
    }
    trimmed
        .get(..trimmed.floor_char_boundary(MAX_QUERY_CHARS))
        .unwrap_or(trimmed)
}

#[must_use]
pub fn parse_query(raw: &str) -> ParsedQuery<'_> {
    let bounded = bound_query_slice(raw);
    if let Some(rest) = bounded
        .get(..7)
        .filter(|p| p.eq_ignore_ascii_case("select:"))
        .and_then(|_| bounded.get(7..))
    {
        let mut names = SmallVec::new();
        for item in rest
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .take(MAX_SELECT_NAMES)
        {
            names.push(item);
        }
        return ParsedQuery::Select(names);
    }
    if bounded.starts_with("mcp__") && bounded.len() > 5 && !bounded.contains(char::is_whitespace) {
        return ParsedQuery::Prefix(bounded);
    }
    let (mut required, mut optional, mut total) = (SmallVec::new(), SmallVec::new(), 0usize);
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

pub fn split_identifier_tokens<'a>(input: &'a str, mut on_token: impl FnMut(&'a str)) {
    split_multilingual_tokens(input, |tok, _| on_token(tok));
}
