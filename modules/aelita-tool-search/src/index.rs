//! 扁平连续 Arena BM25 倒排索引（构建期一次性小写切词，查询期零 per-doc 分配、零锁）。

use std::cmp::Ordering;
use std::fmt::Debug;
use std::str;

use aelita_tools::{ToolRegistry, ToolSource};
use ahash::AHashMap;
use serde_json::Value;
use smallvec::{SmallVec, smallvec};

use crate::query::{
    ParsedQuery, ToolSearchHit, ToolSearchQuery, bound_query_slice, parse_query,
    split_identifier_tokens,
};

/// 字段位掩码：决定各字段命中权重。
pub const FIELD_NAME_PART: u8 = 0b0001;
pub const FIELD_SEARCH_HINT: u8 = 0b0010;
pub const FIELD_SCHEMA_PROP: u8 = 0b0100;
pub const FIELD_DESCRIPTION: u8 = 0b1000;

const BM25_K1: f32 = 1.2;
const BM25_B: f32 = 0.75;
const EXACT_MATCH_SCORE: f32 = 100.0;
const PREFIX_MATCH_SCORE: f32 = 50.0;
const SUBSTRING_MATCH_SCALE: f32 = 0.5;
const SUBSTRING_MIN_BYTES: usize = 3;
const STACK_LOWER_BUF_BYTES: usize = 64;
const MAX_SCHEMA_INDEX_DEPTH: usize = 6;
const NAME_BONUS_MCP: f32 = 12.0;
const NAME_BONUS_BUILTIN: f32 = 10.0;
const SEARCH_HINT_BONUS: f32 = 4.0;
const SCHEMA_PROP_BONUS: f32 = 3.0;
const DESCRIPTION_BONUS: f32 = 2.0;

/// 8 字节紧凑倒排项（完美对齐 CPU L1/L2 Cache Line）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Posting {
    doc_id: u32,
    field_mask: u8,
    tf: u16,
}

/// 词典条目：指向 `term_arena` 与 `postings` 切片（16 字节）。
#[derive(Debug, Clone, Copy)]
struct TermEntry {
    term_offset: u32,
    term_len: u16,
    posting_start: u32,
    posting_len: u32,
    idf: f32,
}

/// 可插拔工具检索引擎 Trait（零锁 `Send + Sync`）。
pub trait ToolSearchEngine: Send + Sync + Debug {
    fn search(
        &self,
        registry: &ToolRegistry,
        query: &ToolSearchQuery,
        scratch_scores: &mut Vec<f32>,
        out: &mut SmallVec<[ToolSearchHit; 8]>,
    );
}

/// 绑定到特定 `ToolRegistry::revision` 的只读扁平连续 Arena BM25 倒排索引。
#[derive(Debug)]
pub struct ArenaBm25SearchIndex {
    pub registry_revision: u64,
    deferred_doc_count: u32,
    avg_doc_len: f32,
    /// `doc_lengths[tool_index]`：非延迟工具为 0。
    doc_lengths: Box<[u32]>,
    /// 延迟工具标志位数组（按 `tool_index` 索引，`O(1)` 判定）。
    is_deferred: Box<[bool]>,
    is_mcp: Box<[bool]>,
    /// 全部去重小写词项拼接在同一块连续字符串中。
    term_arena: Box<str>,
    /// 按词项字典序排列的词典表（支持 `binary_search_by` 零分配查找）。
    terms: Box<[TermEntry]>,
    /// 全部倒排记录拼接在连续数组中。
    postings: Box<[Posting]>,
}

impl ArenaBm25SearchIndex {
    /// 从不可变 [`ToolRegistry`] 一次性构建扁平连续 Arena 倒排索引。
    #[must_use]
    pub fn build(registry: &ToolRegistry) -> Self {
        let total = registry.entries.len();
        let mut doc_lengths = vec![0u32; total];
        let mut is_deferred = vec![false; total];
        let mut is_mcp = vec![false; total];
        let mut inverted: AHashMap<String, Vec<Posting>> = AHashMap::new();
        let mut deferred_doc_count = 0u32;
        let mut total_terms_len = 0u64;

        for (raw_idx, tool) in registry.entries.iter().enumerate() {
            let desc = tool.descriptor();
            if !desc.exposure.is_deferred() {
                continue;
            }
            let Ok(doc_id) = u32::try_from(raw_idx) else {
                continue;
            };
            is_deferred[raw_idx] = true;
            is_mcp[raw_idx] = matches!(desc.source, ToolSource::Mcp { .. });
            deferred_doc_count = deferred_doc_count.saturating_add(1);

            let mut doc_terms: AHashMap<String, (u8, u16)> = AHashMap::new();
            let mut token_count = 0u32;

            let mut ingest = |text: &str, field_bit: u8| {
                split_identifier_tokens(text, |raw_tok| {
                    let lower = if raw_tok.is_ascii() {
                        raw_tok.to_ascii_lowercase()
                    } else {
                        raw_tok.to_lowercase()
                    };
                    if lower.is_empty() {
                        return;
                    }
                    let entry = doc_terms.entry(lower).or_insert((0, 0));
                    entry.0 |= field_bit;
                    entry.1 = entry.1.saturating_add(1);
                    token_count = token_count.saturating_add(1);
                });
            };

            ingest(desc.name.as_str(), FIELD_NAME_PART);
            if let Some(ns) = desc.namespace.as_deref() {
                ingest(ns, FIELD_NAME_PART);
            }
            if let Some(hint) = desc.search_hint.as_deref() {
                ingest(hint, FIELD_SEARCH_HINT);
            }
            if let Some(ns_desc) = desc.namespace_description.as_deref() {
                ingest(ns_desc, FIELD_DESCRIPTION);
            }
            ingest(desc.description.as_ref(), FIELD_DESCRIPTION);
            collect_schema_properties(tool.schema_value(), 0, &mut |text, field_bit| {
                ingest(text, field_bit);
            });

            doc_lengths[raw_idx] = token_count;
            total_terms_len = total_terms_len.saturating_add(u64::from(token_count));

            for (term, (field_mask, tf)) in doc_terms {
                inverted.entry(term).or_default().push(Posting {
                    doc_id,
                    field_mask,
                    tf,
                });
            }
        }

        let avg_doc_len = if deferred_doc_count > 0 {
            (total_terms_len as f32 / deferred_doc_count as f32).max(1.0)
        } else {
            1.0
        };

        let mut sorted_terms: Vec<(String, Vec<Posting>)> = inverted.into_iter().collect();
        sorted_terms.sort_unstable_by(|a, b| a.0.cmp(&b.0));

        let arena_bytes: usize = sorted_terms.iter().map(|(t, _)| t.len()).sum();
        let posting_count: usize = sorted_terms.iter().map(|(_, p)| p.len()).sum();
        let mut term_arena = String::with_capacity(arena_bytes);
        let mut terms = Vec::with_capacity(sorted_terms.len());
        let mut postings = Vec::with_capacity(posting_count);

        let n_docs = deferred_doc_count as f32;
        for (term, mut plist) in sorted_terms {
            let Ok(term_offset) = u32::try_from(term_arena.len()) else {
                continue;
            };
            let Ok(term_len) = u16::try_from(term.len()) else {
                continue;
            };
            let Ok(posting_start) = u32::try_from(postings.len()) else {
                continue;
            };
            plist.sort_unstable_by_key(|p| p.doc_id);
            let Ok(posting_len) = u32::try_from(plist.len()) else {
                continue;
            };

            let df = posting_len as f32;
            let idf = (((n_docs - df + 0.5) / (df + 0.5)) + 1.0).ln().max(0.0);

            term_arena.push_str(&term);
            postings.extend(plist);
            terms.push(TermEntry {
                term_offset,
                term_len,
                posting_start,
                posting_len,
                idf,
            });
        }

        Self {
            registry_revision: registry.revision,
            deferred_doc_count,
            avg_doc_len,
            doc_lengths: doc_lengths.into_boxed_slice(),
            is_deferred: is_deferred.into_boxed_slice(),
            is_mcp: is_mcp.into_boxed_slice(),
            term_arena: term_arena.into_boxed_str(),
            terms: terms.into_boxed_slice(),
            postings: postings.into_boxed_slice(),
        }
    }

    /// 返回已编入索引的延迟工具总数（供无匹配时向模型如实报告可检索规模）。
    #[inline]
    #[must_use]
    pub const fn deferred_doc_count(&self) -> u32 {
        self.deferred_doc_count
    }

    #[inline]
    fn term_str(&self, entry: TermEntry) -> Option<&str> {
        let start = entry.term_offset as usize;
        let end = start.saturating_add(usize::from(entry.term_len));
        self.term_arena.get(start..end)
    }

    #[inline]
    fn postings_for(&self, entry: TermEntry) -> Option<&[Posting]> {
        let start = entry.posting_start as usize;
        let end = start.saturating_add(entry.posting_len as usize);
        self.postings.get(start..end)
    }

    #[inline]
    fn lookup_exact_term(&self, lower_term: &str) -> Option<TermEntry> {
        match self.terms.binary_search_by(|entry| match self.term_str(*entry) {
            Some(candidate) => candidate.cmp(lower_term),
            None => Ordering::Less,
        }) {
            Ok(pos) => self.terms.get(pos).copied(),
            Err(_not_found) => None,
        }
    }

    /// 零堆分配查询：仅在 ASCII 长度 <= 64 时用栈缓冲转小写，彻底消除查询期堆分配。
    fn search_term_postings<F: FnMut(TermEntry, bool)>(&self, raw_term: &str, mut on_match: F) {
        let mut stack_buf = [0u8; STACK_LOWER_BUF_BYTES];
        let owned;
        let lower: &str = if raw_term.is_ascii()
            && let Some(dst_slice) = stack_buf.get_mut(..raw_term.len())
        {
            for (dst, &src) in dst_slice.iter_mut().zip(raw_term.as_bytes()) {
                *dst = src.to_ascii_lowercase();
            }
            match str::from_utf8(dst_slice) {
                Ok(s) => s,
                Err(_invalid_utf8) => {
                    owned = raw_term.to_ascii_lowercase();
                    owned.as_str()
                }
            }
        } else {
            owned = if raw_term.is_ascii() {
                raw_term.to_ascii_lowercase()
            } else {
                raw_term.to_lowercase()
            };
            owned.as_str()
        };

        if let Some(exact) = self.lookup_exact_term(lower) {
            on_match(exact, true);
        }

        // 前缀/子串召回（仅在词项字节长度 >= 3 时扫描词典，零堆分配）。
        if lower.len() >= SUBSTRING_MIN_BYTES {
            for &entry in &self.terms {
                if let Some(candidate) = self.term_str(entry)
                    && candidate != lower
                    && candidate.contains(lower)
                {
                    on_match(entry, false);
                }
            }
        }
    }
}

impl ToolSearchEngine for ArenaBm25SearchIndex {
    fn search(
        &self,
        registry: &ToolRegistry,
        query: &ToolSearchQuery,
        scratch_scores: &mut Vec<f32>,
        out: &mut SmallVec<[ToolSearchHit; 8]>,
    ) {
        out.clear();
        if self.deferred_doc_count == 0 || registry.is_empty() {
            return;
        }
        let limit = query.effective_limit();
        let bounded = bound_query_slice(&query.query);
        if bounded.is_empty() {
            return;
        }

        // 1. 全名精确匹配快路径（零分配 O(1)）。
        if let Some(idx) = registry.find_index_by_str(bounded)
            && self.is_deferred.get(idx).copied() == Some(true)
            && let Ok(tool_index) = u32::try_from(idx)
        {
            out.push(ToolSearchHit {
                tool_index,
                score: EXACT_MATCH_SCORE,
            });
            return;
        }

        match parse_query(bounded) {
            ParsedQuery::Select(names) => {
                for name in names {
                    if let Some(idx) = registry.find_index_by_str(name)
                        && self.is_deferred.get(idx).copied() == Some(true)
                        && let Ok(tool_index) = u32::try_from(idx)
                        && !out.iter().any(|h| h.tool_index == tool_index)
                    {
                        out.push(ToolSearchHit {
                            tool_index,
                            score: EXACT_MATCH_SCORE,
                        });
                        if out.len() >= limit {
                            break;
                        }
                    }
                }
            }
            ParsedQuery::Prefix(prefix) => {
                for (raw_idx, tool) in registry.entries.iter().enumerate() {
                    if self.is_deferred.get(raw_idx).copied() != Some(true) {
                        continue;
                    }
                    if tool.descriptor().name.as_str().starts_with(prefix)
                        && let Ok(tool_index) = u32::try_from(raw_idx)
                    {
                        out.push(ToolSearchHit {
                            tool_index,
                            score: PREFIX_MATCH_SCORE,
                        });
                        if out.len() >= limit {
                            break;
                        }
                    }
                }
            }
            ParsedQuery::Keywords { required, optional } => {
                let n = registry.entries.len();
                if scratch_scores.len() < n {
                    scratch_scores.resize(n, 0.0);
                } else {
                    scratch_scores[..n].fill(0.0);
                }

                // 展开全部 `+term` 子词项：复合必选词（如 `+stock_quote`）要求每个子词均命中；纯标点 `+---` 自动忽略。
                let mut required_subtokens: SmallVec<[&str; 8]> = SmallVec::new();
                for req_term in &required {
                    split_identifier_tokens(req_term, |sub| {
                        required_subtokens.push(sub);
                    });
                }

                let req_count = required_subtokens.len();
                let mut req_hits: SmallVec<[u8; 64]> = if req_count > 0 {
                    smallvec![0u8; n]
                } else {
                    SmallVec::new()
                };
                let mut seen_this_req: SmallVec<[u8; 64]> = if req_count > 0 {
                    smallvec![0u8; n]
                } else {
                    SmallVec::new()
                };

                for sub in &required_subtokens {
                    seen_this_req.fill(0);
                    self.score_single_token(sub, scratch_scores, Some(&mut seen_this_req));
                    for (slot, &hit) in req_hits.iter_mut().zip(seen_this_req.iter()) {
                        if hit != 0 {
                            *slot = slot.saturating_add(1);
                        }
                    }
                }

                for opt_term in &optional {
                    split_identifier_tokens(opt_term, |sub| {
                        self.score_single_token(sub, scratch_scores, None);
                    });
                }

                for (raw_idx, &score) in scratch_scores[..n].iter().enumerate() {
                    if score <= 0.0 || self.is_deferred.get(raw_idx).copied() != Some(true) {
                        continue;
                    }
                    if req_count > 0
                        && let Some(&matched) = req_hits.get(raw_idx)
                        && (matched as usize) < req_count
                    {
                        continue;
                    }
                    let Ok(tool_index) = u32::try_from(raw_idx) else {
                        continue;
                    };
                    insert_top_k(out, ToolSearchHit { tool_index, score }, limit);
                }
            }
        }
    }
}

impl ArenaBm25SearchIndex {
    fn score_single_token(
        &self,
        raw_token: &str,
        scratch_scores: &mut [f32],
        mut hit_marker: Option<&mut [u8]>,
    ) {
        self.search_term_postings(raw_token, |entry, is_exact| {
            let match_scale = if is_exact { 1.0 } else { SUBSTRING_MATCH_SCALE };
            let Some(postings) = self.postings_for(entry) else {
                return;
            };
            for &posting in postings {
                let idx = posting.doc_id as usize;
                let Some(score_slot) = scratch_scores.get_mut(idx) else {
                    continue;
                };
                if let Some(marker) = hit_marker.as_deref_mut()
                    && let Some(flag) = marker.get_mut(idx)
                {
                    *flag = 1;
                }

                let dl = self.doc_lengths.get(idx).copied().unwrap_or(1).max(1) as f32;
                let tf = f32::from(posting.tf);
                let bm25 = entry.idf * ((tf * (BM25_K1 + 1.0))
                    / (tf + BM25_K1 * (1.0 - BM25_B + BM25_B * (dl / self.avg_doc_len))));

                let mcp_boost = self.is_mcp.get(idx).copied() == Some(true);
                let mut field_bonus = 0.0f32;
                if (posting.field_mask & FIELD_NAME_PART) != 0 {
                    field_bonus += if mcp_boost {
                        NAME_BONUS_MCP
                    } else {
                        NAME_BONUS_BUILTIN
                    };
                }
                if (posting.field_mask & FIELD_SEARCH_HINT) != 0 {
                    field_bonus += SEARCH_HINT_BONUS;
                }
                if (posting.field_mask & FIELD_SCHEMA_PROP) != 0 {
                    field_bonus += SCHEMA_PROP_BONUS;
                }
                if (posting.field_mask & FIELD_DESCRIPTION) != 0 {
                    field_bonus += DESCRIPTION_BONUS;
                }

                *score_slot += (bm25 + field_bonus) * match_scale;
            }
        });
    }
}

fn insert_top_k(out: &mut SmallVec<[ToolSearchHit; 8]>, item: ToolSearchHit, limit: usize) {
    let pos = out
        .binary_search_by(|existing| {
            item.score
                .partial_cmp(&existing.score)
                .unwrap_or(Ordering::Equal)
                .then_with(|| existing.tool_index.cmp(&item.tool_index))
        })
        .unwrap_or_else(|idx| idx);
    if pos < limit {
        out.insert(pos, item);
        if out.len() > limit {
            let _dropped = out.pop();
        }
    }
}

/// 同时索引 Schema 参数名（`FIELD_SCHEMA_PROP`）与参数描述（`FIELD_DESCRIPTION`），对齐 G8 检索覆盖要求。
fn collect_schema_properties(
    schema: &Value,
    depth: usize,
    on_field: &mut impl FnMut(&str, u8),
) {
    if depth >= MAX_SCHEMA_INDEX_DEPTH {
        return;
    }
    let Some(map) = schema.as_object() else {
        return;
    };
    if let Some(props) = map.get("properties").and_then(Value::as_object) {
        for (prop_name, sub_schema) in props {
            on_field(prop_name, FIELD_SCHEMA_PROP);
            if let Some(prop_desc) = sub_schema.get("description").and_then(Value::as_str) {
                on_field(prop_desc, FIELD_DESCRIPTION);
            }
            collect_schema_properties(sub_schema, depth + 1, on_field);
        }
    }
    if let Some(items) = map.get("items") {
        collect_schema_properties(items, depth + 1, on_field);
    }
}
