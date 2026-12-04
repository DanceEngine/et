//! 零锁大规模混合语义工具检索引擎：
//! - 通道 1：扁平连续 Arena BM25F（支持英语词干归一化、停用词抑制、`O(log V)` 前缀范围查找、CJK 二元/一元切词）；
//! - 通道 2：双语跨语言概念词簇倒排索引（IDF 加权，支持中英同义/近义语义召回）；
//! - 通道 3：扁平 `u32` 打包 3-gram 字符子词索引（拼写容错、缩写与模糊召回，消除大规模全词典线性扫描）；
//! - 通道 4：可选稠密语义向量矩阵（[`DenseToolEmbeddings`] 余弦相似度），通过加权 RRF 倒排秩融合；
//! - 兜底恢复：必选词自动松弛 + 模糊召回标记 + 零命中命名空间目录提示（G1 / G8）。

use std::cmp::Ordering;
use std::fmt::Debug;
use std::str;

use aelita_tools::{ToolRegistry, ToolSource};
use ahash::{AHashMap, AHashSet};
use serde_json::Value;
use smallvec::SmallVec;

use crate::query::{
    ParsedQuery, ToolSearchHit, ToolSearchQuery, bound_query_slice, parse_query,
};
use crate::semantic::{
    CONCEPT_COUNT, DenseToolEmbeddings, STEM_STACK_BUF_BYTES, emit_ascii_trigrams, emit_cjk_ngrams,
    is_stopword, is_stopword_ignore_ascii_case, lookup_cjk_skip_concepts, lookup_concepts,
    split_multilingual_tokens, stem_english_ascii,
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
const EXACT_TOKEN_SCALE: f32 = 1.0;
const STEM_TOKEN_SCALE: f32 = 0.85;
const PREFIX_TOKEN_SCALE: f32 = 0.55;
const CJK_UNIGRAM_SCALE: f32 = 0.25;
const PREFIX_MIN_BYTES: usize = 3;
const MAX_PREFIX_TERM_EXPANSIONS: usize = 24;
const STACK_LOWER_BUF_BYTES: usize = 64;
const MAX_SCHEMA_INDEX_DEPTH: usize = 6;

const NAME_BONUS_MCP: f32 = 12.0;
const NAME_BONUS_BUILTIN: f32 = 10.0;
const SEARCH_HINT_BONUS: f32 = 4.0;
const SCHEMA_PROP_BONUS: f32 = 3.0;
const DESCRIPTION_BONUS: f32 = 2.0;

/// 概念倒排中按工具内概念证据强度（名称/提示 +2，描述 +1，封顶 16）的对数增益系数。
const CONCEPT_STRENGTH_LOG_SCALE: f32 = 0.45;
const MAX_CONCEPT_STRENGTH: u8 = 16;
/// 3-gram 停用阈值：超过 35% 文档（且至少 64 个工具）的通用 3-gram 裁剪，保护大规模精度与性能。
const TRIGRAM_MAX_DF_PERCENT: usize = 35;
const TRIGRAM_MIN_DF_FLOOR: usize = 64;
const MIN_TRIGRAM_MATCHES: u16 = 2;

/// RRF + 主峰归一化融合超参（兼顾跨通道尺度稳定与得分差距敏感度）。
const RRF_K: f32 = 20.0;
const RRF_POOL_SIZE: usize = 64;
const RRF_WEIGHT_LEXICAL: f32 = 3.0;
const RRF_WEIGHT_DENSE: f32 = 2.8;
const RRF_WEIGHT_CONCEPT: f32 = 2.4;
const RRF_WEIGHT_TRIGRAM: f32 = 0.9;
const FUSION_RANK_ALPHA: f32 = 0.55;
const FUSION_SCORE_BETA: f32 = 0.45;
const CONCEPT_MULTI_HIT_BONUS: f32 = 0.65;
/// 仅在模糊 3-gram 通道且有极弱交集时的最小触发阈值。
const MIN_TRIGRAM_RATIO: f32 = 0.12;

/// 8 字节紧凑词法倒排项（完美对齐 CPU L1/L2 Cache Line）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Posting {
    doc_id: u32,
    field_mask: u8,
    tf: u16,
}

/// 16 字节词典条目：指向 `term_arena` 与 `postings` 切片。
#[derive(Debug, Clone, Copy)]
struct TermEntry {
    term_offset: u32,
    term_len: u16,
    posting_start: u32,
    posting_len: u32,
    idf: f32,
}

/// 8 字节概念倒排项（记录工具内命中的概念证据强度，精准区分主职能工具与泛关联工具）。
#[derive(Debug, Clone, Copy)]
struct ConceptPosting {
    doc_id: u32,
    strength: u8,
}

/// 12 字节打包 `u32` 3-gram 词典条目。
#[derive(Debug, Clone, Copy)]
struct TrigramEntry {
    key: u32,
    posting_start: u32,
    posting_len: u32,
}

/// 跨查询可复用的零堆分配暂存缓冲（即便在 2,000+ 工具规模下，预热后查询严格 0 次堆分配）。
#[derive(Debug, Default)]
pub struct ToolSearchScratch {
    lexical_scores: Vec<f32>,
    concept_scores: Vec<f32>,
    trigram_hits: Vec<u16>,
    dense_scores: Vec<f32>,
    fused_scores: Vec<f32>,
    req_hits: Vec<u8>,
    seen_req: Vec<u8>,
    lexical_rank: Vec<ToolSearchHit>,
    concept_rank: Vec<ToolSearchHit>,
    trigram_rank: Vec<ToolSearchHit>,
    dense_rank: Vec<ToolSearchHit>,
}

impl ToolSearchScratch {
    /// 按注册表规模一次性预分配全部通道缓冲。
    #[must_use]
    pub fn with_capacity(entry_count: usize) -> Self {
        Self {
            lexical_scores: vec![0.0; entry_count],
            concept_scores: vec![0.0; entry_count],
            trigram_hits: vec![0; entry_count],
            dense_scores: vec![0.0; entry_count],
            fused_scores: vec![0.0; entry_count],
            req_hits: vec![0; entry_count],
            seen_req: vec![0; entry_count],
            lexical_rank: Vec::with_capacity(RRF_POOL_SIZE),
            concept_rank: Vec::with_capacity(RRF_POOL_SIZE),
            trigram_rank: Vec::with_capacity(RRF_POOL_SIZE),
            dense_rank: Vec::with_capacity(RRF_POOL_SIZE),
        }
    }

    fn prepare_for(&mut self, n: usize) {
        zero_resize(&mut self.lexical_scores, n, 0.0);
        zero_resize(&mut self.concept_scores, n, 0.0);
        zero_resize(&mut self.trigram_hits, n, 0);
        zero_resize(&mut self.dense_scores, n, 0.0);
        zero_resize(&mut self.fused_scores, n, 0.0);
        self.lexical_rank.clear();
        self.concept_rank.clear();
        self.trigram_rank.clear();
        self.dense_rank.clear();
    }

    fn prepare_req(&mut self, n: usize) {
        zero_resize(&mut self.req_hits, n, 0);
        zero_resize(&mut self.seen_req, n, 0);
    }
}

fn zero_resize<T: Copy>(buf: &mut Vec<T>, n: usize, zero: T) {
    if buf.len() < n {
        buf.resize(n, zero);
    }
    if let Some(slice) = buf.get_mut(..n) {
        slice.fill(zero);
    }
}

/// 单次检索的事实诊断标记（用于向模型如实报告松弛或模糊降级，遵守 G1）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SearchDiagnostics {
    /// 严格 `+term` 交集无命中，已自动松弛为软评分召回。
    pub relaxed_required: bool,
    /// 词法与概念通道均未命中，结果来自 3-gram 拼写容错模糊兜底。
    pub fuzzy_fallback: bool,
    /// 本次检索融合了外部稠密语义向量余弦相似度。
    pub used_dense_semantic: bool,
}

/// 可插拔工具检索引擎 Trait（零锁 `Send + Sync`）。
pub trait ToolSearchEngine: Send + Sync + Debug {
    fn search_hybrid(
        &self,
        registry: &ToolRegistry,
        query: &ToolSearchQuery,
        query_embedding: Option<&[f32]>,
        scratch: &mut ToolSearchScratch,
        out: &mut SmallVec<[ToolSearchHit; 8]>,
    ) -> SearchDiagnostics;

    fn search(
        &self,
        registry: &ToolRegistry,
        query: &ToolSearchQuery,
        scratch: &mut ToolSearchScratch,
        out: &mut SmallVec<[ToolSearchHit; 8]>,
    ) -> SearchDiagnostics {
        self.search_hybrid(registry, query, None, scratch, out)
    }
}

/// 绑定到特定 `ToolRegistry::revision` 的只读大规模混合语义检索引擎（零锁、连续 Arena）。
#[derive(Debug)]
pub struct ArenaBm25SearchIndex {
    pub registry_revision: u64,
    deferred_doc_count: u32,
    avg_doc_len: f32,
    doc_lengths: Box<[u32]>,
    is_deferred: Box<[bool]>,
    is_mcp: Box<[bool]>,
    /// 通道 1：词法 + 词干 + CJK 倒排 Arena。
    term_arena: Box<str>,
    terms: Box<[TermEntry]>,
    postings: Box<[Posting]>,
    /// 通道 2：32 个双语概念词簇扁平倒排 Arena + IDF 表。
    concept_offsets: [u32; CONCEPT_COUNT + 1],
    concept_idfs: [f32; CONCEPT_COUNT],
    concept_postings: Box<[ConceptPosting]>,
    /// 通道 3：扁平 `u32` 3-gram 拼写容错倒排 Arena。
    trigram_entries: Box<[TrigramEntry]>,
    trigram_postings: Box<[u32]>,
    /// 通道 4：可选稠密语义向量矩阵。
    dense: Option<DenseToolEmbeddings>,
}

impl ArenaBm25SearchIndex {
    /// 从不可变 [`ToolRegistry`] 一次性构建 3 通道扁平连续 Arena 混合语义索引。
    #[must_use]
    pub fn build(registry: &ToolRegistry) -> Self {
        let total = registry.entries.len();
        let mut doc_lengths = vec![0u32; total];
        let mut is_deferred = vec![false; total];
        let mut is_mcp = vec![false; total];
        let mut inverted: AHashMap<String, Vec<Posting>> = AHashMap::new();
        let mut concept_buckets: Vec<Vec<ConceptPosting>> =
            (0..CONCEPT_COUNT).map(|_| Vec::new()).collect();
        let mut trigram_map: AHashMap<u32, Vec<u32>> = AHashMap::new();
        let mut deferred_doc_count = 0u32;
        let mut total_terms_len = 0u64;
        let mut stem_buf = [0u8; STEM_STACK_BUF_BYTES];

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
            let mut doc_concepts: [u8; CONCEPT_COUNT] = [0u8; CONCEPT_COUNT];
            let mut doc_trigrams: AHashSet<u32> = AHashSet::new();
            let mut token_count = 0u32;

            let mut record_term = |term: &str, field_bit: u8, count_len: bool| {
                if term.is_empty() || is_stopword(term) {
                    return;
                }
                if let Some(entry) = doc_terms.get_mut(term) {
                    entry.0 |= field_bit;
                    entry.1 = entry.1.saturating_add(1);
                } else {
                    let _prev = doc_terms.insert(term.to_owned(), (field_bit, 1));
                }
                if count_len {
                    token_count = token_count.saturating_add(1);
                }
            };

            let mut ingest_text = |text: &str, field_bit: u8, index_trigrams: bool| {
                let high_salience =
                    (field_bit & (FIELD_NAME_PART | FIELD_SEARCH_HINT | FIELD_SCHEMA_PROP)) != 0;
                split_multilingual_tokens(text, |raw_tok, is_cjk| {
                    if is_cjk {
                        emit_cjk_ngrams(raw_tok, |gram, is_bigram| {
                            if is_bigram {
                                record_term(gram, field_bit, true);
                                lookup_concepts(gram, |cid| {
                                    record_concept(&mut doc_concepts, cid, high_salience);
                                });
                            } else {
                                record_term(gram, field_bit, false);
                            }
                        });
                        lookup_cjk_skip_concepts(raw_tok, |cid| {
                            record_concept(&mut doc_concepts, cid, high_salience);
                        });
                        return;
                    }

                    let lower = if raw_tok.is_ascii() {
                        raw_tok.to_ascii_lowercase()
                    } else {
                        raw_tok.to_lowercase()
                    };
                    if lower.is_empty() || is_stopword(&lower) {
                        return;
                    }

                    record_term(&lower, field_bit, true);
                    lookup_concepts(&lower, |cid| {
                        record_concept(&mut doc_concepts, cid, high_salience);
                    });

                    let stem = stem_english_ascii(&lower, &mut stem_buf);
                    if stem != lower.as_str() {
                        record_term(stem, field_bit, false);
                        lookup_concepts(stem, |cid| {
                            record_concept(&mut doc_concepts, cid, high_salience);
                        });
                    }

                    if index_trigrams && lower.len() >= 3 && lower.is_ascii() {
                        emit_ascii_trigrams(&lower, |tri| {
                            let _ins = doc_trigrams.insert(tri);
                        });
                    }
                });
            };

            ingest_text(desc.name.as_str(), FIELD_NAME_PART, true);
            if let Some(ns) = desc.namespace.as_deref() {
                ingest_text(ns, FIELD_NAME_PART, true);
            }
            if let Some(hint) = desc.search_hint.as_deref() {
                ingest_text(hint, FIELD_SEARCH_HINT, true);
            }
            if let Some(ns_desc) = desc.namespace_description.as_deref() {
                ingest_text(ns_desc, FIELD_DESCRIPTION, false);
            }
            ingest_text(desc.description.as_ref(), FIELD_DESCRIPTION, true);
            collect_schema_properties(tool.schema_value(), 0, &mut |text, field_bit| {
                ingest_text(text, field_bit, field_bit == FIELD_SCHEMA_PROP);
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
            for (cid, &strength) in doc_concepts.iter().enumerate() {
                if strength > 0
                    && let Some(bucket) = concept_buckets.get_mut(cid)
                {
                    bucket.push(ConceptPosting { doc_id, strength });
                }
            }
            for tri in doc_trigrams {
                trigram_map.entry(tri).or_default().push(doc_id);
            }
        }

        let avg_doc_len = if deferred_doc_count > 0 {
            (total_terms_len as f32 / deferred_doc_count as f32).max(1.0)
        } else {
            1.0
        };

        // 1. 打包词法 BM25F Arena（按词项严格排序，支撑 O(log V) 精确与前缀范围二分）。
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

        // 2. 打包双语概念倒排 Arena（IDF 加权，让稀缺领域概念权重显著高于泛化动词）。
        let mut concept_offsets = [0u32; CONCEPT_COUNT + 1];
        let mut concept_idfs = [0.0f32; CONCEPT_COUNT];
        let total_concept_postings: usize = concept_buckets.iter().map(Vec::len).sum();
        let mut concept_postings = Vec::with_capacity(total_concept_postings);

        for (cid, mut bucket) in concept_buckets.into_iter().enumerate() {
            concept_offsets[cid] = u32::try_from(concept_postings.len()).unwrap_or(u32::MAX);
            bucket.sort_unstable_by_key(|p| p.doc_id);
            let df = bucket.len() as f32;
            if df > 0.0 {
                concept_idfs[cid] = (((n_docs - df + 0.5) / (df + 0.5)) + 1.0).ln().max(0.25);
            }
            concept_postings.extend(bucket);
        }
        concept_offsets[CONCEPT_COUNT] =
            u32::try_from(concept_postings.len()).unwrap_or(u32::MAX);

        // 3. 打包扁平 u32 3-gram 倒排 Arena（裁剪高频停用 trigram，保 1,000+ 工具下微秒级召回）。
        let max_tri_df = ((deferred_doc_count as usize) * TRIGRAM_MAX_DF_PERCENT / 100)
            .max(TRIGRAM_MIN_DF_FLOOR);
        let mut sorted_trigrams: Vec<(u32, Vec<u32>)> = trigram_map
            .into_iter()
            .filter(|(_, docs)| docs.len() <= max_tri_df)
            .collect();
        sorted_trigrams.sort_unstable_by_key(|(k, _)| *k);

        let total_tri_postings: usize = sorted_trigrams.iter().map(|(_, d)| d.len()).sum();
        let mut trigram_entries = Vec::with_capacity(sorted_trigrams.len());
        let mut trigram_postings = Vec::with_capacity(total_tri_postings);

        for (key, mut docs) in sorted_trigrams {
            let Ok(posting_start) = u32::try_from(trigram_postings.len()) else {
                continue;
            };
            docs.sort_unstable();
            let Ok(posting_len) = u32::try_from(docs.len()) else {
                continue;
            };
            trigram_postings.extend(docs);
            trigram_entries.push(TrigramEntry {
                key,
                posting_start,
                posting_len,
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
            concept_offsets,
            concept_idfs,
            concept_postings: concept_postings.into_boxed_slice(),
            trigram_entries: trigram_entries.into_boxed_slice(),
            trigram_postings: trigram_postings.into_boxed_slice(),
            dense: None,
        }
    }

    /// 挂载稠密语义向量矩阵（开启第 4 路稠密余弦向量 RRF 融合）。
    #[must_use]
    pub fn with_dense_embeddings(mut self, embeddings: DenseToolEmbeddings) -> Self {
        self.dense = Some(embeddings);
        self
    }

    #[inline]
    #[must_use]
    pub const fn has_dense_embeddings(&self) -> bool {
        self.dense.is_some()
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

    /// `O(log V)` 前缀范围二分查找（彻底替代全词典 `O(V)` 线性扫描，支撑数千工具微秒级检索）。
    fn for_each_prefix_term<F: FnMut(TermEntry)>(&self, prefix: &str, mut on_match: F) {
        if prefix.len() < PREFIX_MIN_BYTES {
            return;
        }
        let start = self.terms.partition_point(|entry| match self.term_str(*entry) {
            Some(candidate) => candidate < prefix,
            None => true,
        });
        let mut expanded = 0usize;
        if let Some(tail) = self.terms.get(start..) {
            for &entry in tail {
                let Some(candidate) = self.term_str(entry) else {
                    break;
                };
                if !candidate.starts_with(prefix) {
                    break;
                }
                if candidate != prefix {
                    on_match(entry);
                    expanded += 1;
                    if expanded >= MAX_PREFIX_TERM_EXPANSIONS {
                        break;
                    }
                }
            }
        }
    }

    #[inline]
    fn trigram_docs(&self, tri_key: u32) -> Option<&[u32]> {
        let pos = match self.trigram_entries.binary_search_by_key(&tri_key, |e| e.key) {
            Ok(p) => p,
            Err(_not_found) => return None,
        };
        let entry = self.trigram_entries.get(pos)?;
        let start = entry.posting_start as usize;
        let end = start.saturating_add(entry.posting_len as usize);
        self.trigram_postings.get(start..end)
    }

    /// 零堆分配单 ASCII 词项评分：精确匹配 + 词干归一化 + `O(log V)` 前缀范围 + 概念 + 3-gram。
    fn score_ascii_token(
        &self,
        raw_token: &str,
        lexical_scores: &mut [f32],
        mut hit_marker: Option<&mut [u8]>,
        concept_mask: &mut u32,
        trigram_hits: &mut [u16],
        query_trigram_count: &mut u16,
    ) {
        let mut stack_buf = [0u8; STACK_LOWER_BUF_BYTES];
        let owned;
        let lower: &str = if raw_token.is_ascii()
            && let Some(dst_slice) = stack_buf.get_mut(..raw_token.len())
        {
            for (dst, &src) in dst_slice.iter_mut().zip(raw_token.as_bytes()) {
                *dst = src.to_ascii_lowercase();
            }
            match str::from_utf8(dst_slice) {
                Ok(s) => s,
                Err(_invalid_utf8) => {
                    owned = raw_token.to_ascii_lowercase();
                    owned.as_str()
                }
            }
        } else {
            owned = if raw_token.is_ascii() {
                raw_token.to_ascii_lowercase()
            } else {
                raw_token.to_lowercase()
            };
            owned.as_str()
        };

        if lower.is_empty() || is_stopword(lower) {
            return;
        }

        // 1. 精确词法命中
        if let Some(exact) = self.lookup_exact_term(lower) {
            self.accumulate_posting(
                exact,
                EXACT_TOKEN_SCALE,
                lexical_scores,
                hit_marker.as_deref_mut(),
            );
        }

        // 2. 词干归一化命中（如 deleting -> delet 匹配 delete / deleted）
        let mut stem_buf = [0u8; STEM_STACK_BUF_BYTES];
        let stem = stem_english_ascii(lower, &mut stem_buf);
        if stem != lower
            && let Some(stem_entry) = self.lookup_exact_term(stem)
        {
            self.accumulate_posting(
                stem_entry,
                STEM_TOKEN_SCALE,
                lexical_scores,
                hit_marker.as_deref_mut(),
            );
        }

        // 3. O(log V) 前缀范围扩展（用更短的 stem 触发，例如 "delet" 命中 "delete"/"deletion"）
        let prefix_key = if stem.len() >= PREFIX_MIN_BYTES {
            stem
        } else {
            lower
        };
        self.for_each_prefix_term(prefix_key, |entry| {
            self.accumulate_posting(
                entry,
                PREFIX_TOKEN_SCALE,
                lexical_scores,
                hit_marker.as_deref_mut(),
            );
        });

        // 4. 概念词簇位掩码收集
        lookup_concepts(lower, |cid| {
            if usize::from(cid) < CONCEPT_COUNT {
                *concept_mask |= 1u32 << cid;
            }
        });
        if stem != lower {
            lookup_concepts(stem, |cid| {
                if usize::from(cid) < CONCEPT_COUNT {
                    *concept_mask |= 1u32 << cid;
                }
            });
        }

        // 5. 扁平 u32 3-gram 拼写容错与子词召回
        if lower.is_ascii() && lower.len() >= 3 {
            emit_ascii_trigrams(lower, |tri_key| {
                *query_trigram_count = query_trigram_count.saturating_add(1);
                if let Some(docs) = self.trigram_docs(tri_key) {
                    for &doc_id in docs {
                        if let Some(slot) = trigram_hits.get_mut(doc_id as usize) {
                            *slot = slot.saturating_add(1);
                        }
                    }
                }
            });
        }
    }

    fn score_cjk_run(
        &self,
        cjk_run: &str,
        lexical_scores: &mut [f32],
        mut hit_marker: Option<&mut [u8]>,
        concept_mask: &mut u32,
    ) {
        emit_cjk_ngrams(cjk_run, |gram, is_bigram| {
            if is_stopword(gram) {
                return;
            }
            if is_bigram {
                if let Some(entry) = self.lookup_exact_term(gram) {
                    self.accumulate_posting(
                        entry,
                        EXACT_TOKEN_SCALE,
                        lexical_scores,
                        hit_marker.as_deref_mut(),
                    );
                }
                lookup_concepts(gram, |cid| {
                    if usize::from(cid) < CONCEPT_COUNT {
                        *concept_mask |= 1u32 << cid;
                    }
                });
            } else if let Some(entry) = self.lookup_exact_term(gram) {
                self.accumulate_posting(
                    entry,
                    CJK_UNIGRAM_SCALE,
                    lexical_scores,
                    hit_marker.as_deref_mut(),
                );
            }
        });
        lookup_cjk_skip_concepts(cjk_run, |cid| {
            if usize::from(cid) < CONCEPT_COUNT {
                *concept_mask |= 1u32 << cid;
            }
        });
    }

    fn accumulate_posting(
        &self,
        entry: TermEntry,
        match_scale: f32,
        lexical_scores: &mut [f32],
        mut hit_marker: Option<&mut [u8]>,
    ) {
        let Some(postings) = self.postings_for(entry) else {
            return;
        };
        for &posting in postings {
            let idx = posting.doc_id as usize;
            let Some(score_slot) = lexical_scores.get_mut(idx) else {
                continue;
            };
            if let Some(marker) = hit_marker.as_deref_mut()
                && let Some(flag) = marker.get_mut(idx)
            {
                *flag = 1;
            }

            let Some(&raw_dl) = self.doc_lengths.get(idx) else {
                continue;
            };
            let dl = raw_dl.max(1) as f32;
            let tf = f32::from(posting.tf);
            let bm25 = entry.idf
                * ((tf * (BM25_K1 + 1.0))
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
    }

    fn score_concepts(
        &self,
        concept_mask: u32,
        concept_scores: &mut [f32],
        concept_hit_counts: &mut [u8],
    ) {
        if concept_mask == 0 {
            return;
        }
        concept_hit_counts.fill(0);
        for cid in 0..CONCEPT_COUNT {
            if (concept_mask & (1u32 << cid)) == 0 {
                continue;
            }
            let idf = self.concept_idfs[cid];
            if idf <= 0.0 {
                continue;
            }
            let start = self.concept_offsets[cid] as usize;
            let end = self.concept_offsets[cid + 1] as usize;
            let Some(postings) = self.concept_postings.get(start..end) else {
                continue;
            };
            for &cp in postings {
                let idx = cp.doc_id as usize;
                if let Some(slot) = concept_scores.get_mut(idx) {
                    let boost = 1.0 + f32::from(cp.strength).ln_1p() * CONCEPT_STRENGTH_LOG_SCALE;
                    *slot += idf * boost;
                }
                if let Some(cnt) = concept_hit_counts.get_mut(idx) {
                    *cnt = cnt.saturating_add(1);
                }
            }
        }
        // 多概念交集增益：同时命中“动作 + 领域”（如 remove + database）显著优于单概念泛命中。
        for (score, &cnt) in concept_scores.iter_mut().zip(concept_hit_counts.iter()) {
            if cnt > 1 && *score > 0.0 {
                *score *= 1.0 + f32::from(cnt - 1) * CONCEPT_MULTI_HIT_BONUS;
            }
        }
    }
}

impl ToolSearchEngine for ArenaBm25SearchIndex {
    fn search_hybrid(
        &self,
        registry: &ToolRegistry,
        query: &ToolSearchQuery,
        query_embedding: Option<&[f32]>,
        scratch: &mut ToolSearchScratch,
        out: &mut SmallVec<[ToolSearchHit; 8]>,
    ) -> SearchDiagnostics {
        out.clear();
        let mut diag = SearchDiagnostics::default();
        if self.deferred_doc_count == 0 || registry.is_empty() {
            return diag;
        }
        let limit = query.effective_limit();
        let bounded = bound_query_slice(&query.query);
        if bounded.is_empty() {
            return diag;
        }

        // 1. 全名精确匹配快路径（O(1) 零分配）。
        if let Some(idx) = registry.find_index_by_str(bounded)
            && self.is_deferred.get(idx).copied() == Some(true)
            && let Ok(tool_index) = u32::try_from(idx)
        {
            out.push(ToolSearchHit {
                tool_index,
                score: EXACT_MATCH_SCORE,
            });
            return diag;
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
                        continue;
                    }
                    // 容错展开：模型直接向 `select:` 传入命名空间名（如 `select:calendar,desktop`）时，O(1) 展开该命名空间工具（G2）。
                    if let Some(ns_indices) = registry.namespace_groups.get(name) {
                        for &tool_index in ns_indices {
                            if self.is_deferred.get(tool_index as usize).copied() != Some(true) {
                                continue;
                            }
                            if !out.iter().any(|h| h.tool_index == tool_index) {
                                out.push(ToolSearchHit {
                                    tool_index,
                                    score: PREFIX_MATCH_SCORE,
                                });
                                if out.len() >= limit {
                                    break;
                                }
                            }
                        }
                        if out.len() >= limit {
                            break;
                        }
                    }
                }
            }
            ParsedQuery::Prefix(prefix) => {
                // O(1) 命名空间精确前缀快路径（支持 "mcp__finance" 与 "mcp__finance__"）
                if let Some(after_mcp) = prefix.strip_prefix("mcp__") {
                    let ns_candidate = after_mcp.trim_end_matches('_');
                    if !ns_candidate.contains("__")
                        && let Some(indices) = registry.namespace_groups.get(ns_candidate)
                    {
                        for &tool_index in indices {
                            if self.is_deferred.get(tool_index as usize).copied() != Some(true) {
                                continue;
                            }
                            if let Some(tool) = registry.entries.get(tool_index as usize)
                                && tool.descriptor().name.as_str().starts_with(prefix)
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
                        if !out.is_empty() {
                            return diag;
                        }
                    }
                }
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
                scratch.prepare_for(n);

                let mut required_subtokens: SmallVec<[(&str, bool); 8]> = SmallVec::new();
                for req_term in &required {
                    split_multilingual_tokens(req_term, |sub, is_cjk| {
                        if !is_stopword_ignore_ascii_case(sub) {
                            required_subtokens.push((sub, is_cjk));
                        }
                    });
                }

                let req_count = required_subtokens.len();
                if req_count > 0 {
                    scratch.prepare_req(n);
                }

                let mut concept_mask = 0u32;
                let mut query_trigram_count = 0u16;

                for &(sub, is_cjk) in &required_subtokens {
                    if let Some(seen) = scratch.seen_req.get_mut(..n) {
                        seen.fill(0);
                    }
                    if is_cjk {
                        self.score_cjk_run(
                            sub,
                            &mut scratch.lexical_scores[..n],
                            scratch.seen_req.get_mut(..n),
                            &mut concept_mask,
                        );
                    } else {
                        self.score_ascii_token(
                            sub,
                            &mut scratch.lexical_scores[..n],
                            scratch.seen_req.get_mut(..n),
                            &mut concept_mask,
                            &mut scratch.trigram_hits[..n],
                            &mut query_trigram_count,
                        );
                    }
                    for (slot, &hit) in scratch
                        .req_hits
                        .iter_mut()
                        .take(n)
                        .zip(scratch.seen_req.iter().take(n))
                    {
                        if hit != 0 {
                            *slot = slot.saturating_add(1);
                        }
                    }
                }

                for opt_term in &optional {
                    split_multilingual_tokens(opt_term, |sub, is_cjk| {
                        if is_cjk {
                            self.score_cjk_run(
                                sub,
                                &mut scratch.lexical_scores[..n],
                                None,
                                &mut concept_mask,
                            );
                        } else {
                            self.score_ascii_token(
                                sub,
                                &mut scratch.lexical_scores[..n],
                                None,
                                &mut concept_mask,
                                &mut scratch.trigram_hits[..n],
                                &mut query_trigram_count,
                            );
                        }
                    });
                }

                // 通道 2：双语语义概念词簇评分（复用 seen_req 作零分配多概念命中计数缓冲）
                zero_resize(&mut scratch.seen_req, n, 0);
                self.score_concepts(
                    concept_mask,
                    &mut scratch.concept_scores[..n],
                    &mut scratch.seen_req[..n],
                );

                // 通道 4：可选稠密语义向量余弦评分（强校验 registry_revision 一致，防陈旧向量错配索引）
                if let (Some(dense), Some(q_vec)) = (self.dense.as_ref(), query_embedding)
                    && dense.registry_revision == self.registry_revision
                    && dense.registry_revision == registry.revision
                {
                    dense.score_query_into(q_vec, &mut scratch.dense_scores[..n]);
                    diag.used_dense_semantic = true;
                }

                // 提取各通道 Top-RRF_POOL 候选并做加权 RRF 融合（0 堆分配）
                self.rank_channel_f32(&scratch.lexical_scores[..n], &mut scratch.lexical_rank);
                self.rank_channel_f32(&scratch.concept_scores[..n], &mut scratch.concept_rank);
                if diag.used_dense_semantic {
                    self.rank_channel_f32(&scratch.dense_scores[..n], &mut scratch.dense_rank);
                }
                if query_trigram_count >= MIN_TRIGRAM_MATCHES {
                    self.rank_trigram_channel(
                        &scratch.trigram_hits[..n],
                        query_trigram_count,
                        &mut scratch.trigram_rank,
                    );
                }

                fuse_rrf_into(
                    &scratch.lexical_rank,
                    RRF_WEIGHT_LEXICAL,
                    &mut scratch.fused_scores[..n],
                );
                fuse_rrf_into(
                    &scratch.concept_rank,
                    RRF_WEIGHT_CONCEPT,
                    &mut scratch.fused_scores[..n],
                );
                if diag.used_dense_semantic {
                    fuse_rrf_into(
                        &scratch.dense_rank,
                        RRF_WEIGHT_DENSE,
                        &mut scratch.fused_scores[..n],
                    );
                }
                fuse_rrf_into(
                    &scratch.trigram_rank,
                    RRF_WEIGHT_TRIGRAM,
                    &mut scratch.fused_scores[..n],
                );

                // 收集 Top-K（带严格 +required 过滤）；若 +required 导致 0 命中，自动松弛兜底（G1）。
                collect_fused_top_k(
                    n,
                    &self.is_deferred,
                    &scratch.fused_scores[..n],
                    &scratch.lexical_scores[..n],
                    &scratch.concept_scores[..n],
                    &scratch.req_hits,
                    req_count,
                    limit,
                    out,
                );
                if out.is_empty() && req_count > 0 {
                    diag.relaxed_required = true;
                    collect_fused_top_k(
                        n,
                        &self.is_deferred,
                        &scratch.fused_scores[..n],
                        &scratch.lexical_scores[..n],
                        &scratch.concept_scores[..n],
                        &scratch.req_hits,
                        0,
                        limit,
                        out,
                    );
                }

                // 若词法、概念与稠密通道全部为 0，仅 3-gram 模糊通道命中，则如实标记 fuzzy_fallback。
                if !out.is_empty()
                    && scratch.lexical_rank.is_empty()
                    && scratch.concept_rank.is_empty()
                    && scratch.dense_rank.is_empty()
                    && !scratch.trigram_rank.is_empty()
                {
                    diag.fuzzy_fallback = true;
                }
            }
        }

        diag
    }
}

impl ArenaBm25SearchIndex {
    fn rank_channel_f32(&self, scores: &[f32], rank_out: &mut Vec<ToolSearchHit>) {
        rank_out.clear();
        for (raw_idx, &score) in scores.iter().enumerate() {
            if score <= 0.0 || self.is_deferred.get(raw_idx).copied() != Some(true) {
                continue;
            }
            if let Ok(tool_index) = u32::try_from(raw_idx) {
                insert_top_k_vec(rank_out, ToolSearchHit { tool_index, score }, RRF_POOL_SIZE);
            }
        }
    }

    fn rank_trigram_channel(
        &self,
        tri_hits: &[u16],
        query_trigram_count: u16,
        rank_out: &mut Vec<ToolSearchHit>,
    ) {
        rank_out.clear();
        let denom = f32::from(query_trigram_count.max(1));
        for (raw_idx, &hits) in tri_hits.iter().enumerate() {
            if hits < MIN_TRIGRAM_MATCHES || self.is_deferred.get(raw_idx).copied() != Some(true) {
                continue;
            }
            let ratio = f32::from(hits) / denom;
            if ratio < MIN_TRIGRAM_RATIO {
                continue;
            }
            if let Ok(tool_index) = u32::try_from(raw_idx) {
                insert_top_k_vec(
                    rank_out,
                    ToolSearchHit {
                        tool_index,
                        score: ratio,
                    },
                    RRF_POOL_SIZE,
                );
            }
        }
    }
}

fn fuse_rrf_into(ranked: &[ToolSearchHit], weight: f32, fused: &mut [f32]) {
    let Some(top) = ranked.first() else {
        return;
    };
    let max_score = top.score.max(f32::EPSILON);
    let score_scale = 1.0 / (RRF_K + 1.0);
    for (rank, hit) in ranked.iter().enumerate() {
        if let Some(slot) = fused.get_mut(hit.tool_index as usize) {
            let rrf = 1.0 / (RRF_K + (rank as f32) + 1.0);
            let rel = (hit.score / max_score) * score_scale;
            *slot += weight * (FUSION_RANK_ALPHA * rrf + FUSION_SCORE_BETA * rel);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_fused_top_k(
    n: usize,
    is_deferred: &[bool],
    fused: &[f32],
    lexical: &[f32],
    concept: &[f32],
    req_hits: &[u8],
    req_count: usize,
    limit: usize,
    out: &mut SmallVec<[ToolSearchHit; 8]>,
) {
    for raw_idx in 0..n {
        let score = fused[raw_idx];
        if score <= 0.0 || is_deferred.get(raw_idx).copied() != Some(true) {
            continue;
        }
        if req_count > 0
            && let Some(&matched) = req_hits.get(raw_idx)
            && (matched as usize) < req_count
        {
            continue;
        }
        // 微量精确分值打破 RRF 并列（保证高分精确词法/强概念稳居首位）
        let tie_break = (lexical[raw_idx].min(100.0) * 1e-4) + (concept[raw_idx].min(50.0) * 1e-5);
        if let Ok(tool_index) = u32::try_from(raw_idx) {
            insert_top_k_small(
                out,
                ToolSearchHit {
                    tool_index,
                    score: score + tie_break,
                },
                limit,
            );
        }
    }
}

fn record_concept(doc_concepts: &mut [u8; CONCEPT_COUNT], cid: u16, high_salience: bool) {
    if let Some(slot) = doc_concepts.get_mut(usize::from(cid)) {
        let delta: u8 = if high_salience { 2 } else { 1 };
        *slot = slot.saturating_add(delta).min(MAX_CONCEPT_STRENGTH);
    }
}

fn top_k_insert_pos(slice: &[ToolSearchHit], item: ToolSearchHit) -> usize {
    slice
        .binary_search_by(|existing| {
            item.score
                .partial_cmp(&existing.score)
                .unwrap_or(Ordering::Equal)
                .then_with(|| existing.tool_index.cmp(&item.tool_index))
        })
        .unwrap_or_else(|idx| idx)
}

fn insert_top_k_small(out: &mut SmallVec<[ToolSearchHit; 8]>, item: ToolSearchHit, limit: usize) {
    let pos = top_k_insert_pos(out, item);
    if pos < limit {
        out.insert(pos, item);
        if out.len() > limit {
            let _dropped = out.pop();
        }
    }
}

fn insert_top_k_vec(out: &mut Vec<ToolSearchHit>, item: ToolSearchHit, limit: usize) {
    let pos = top_k_insert_pos(out, item);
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
