//! 零锁大规模混合语义工具检索引擎（BM25F + 词干 + CJK + 概念词簇 + 惰性 3-gram + 可选稠密向量 RRF）。

use std::cmp::Ordering;
use std::fmt::Debug;
use std::str;

use aelita_tools::{ToolRegistry, ToolSource};
use ahash::{AHashMap, AHashSet};
use smallvec::SmallVec;

use crate::query::{
    MAX_QUERY_TERMS, ParsedQuery, ToolSearchHit, ToolSearchQuery, bound_query_slice, parse_query,
};
use crate::semantic::{
    CONCEPT_COUNT, DenseToolEmbeddings, STEM_STACK_BUF_BYTES, emit_ascii_trigrams, emit_cjk_ngrams,
    is_stopword, is_stopword_ignore_ascii_case, lookup_cjk_skip_concepts, lookup_concepts,
    split_multilingual_tokens, split_multilingual_tokens_bounded, stem_english_ascii,
    walk_schema_fields,
};

pub const FIELD_NAME_PART: u8 = 0b0001;
pub const FIELD_SEARCH_HINT: u8 = 0b0010;
pub const FIELD_SCHEMA_PROP: u8 = 0b0100;
pub const FIELD_DESCRIPTION: u8 = 0b1000;

const BM25_K1: f32 = 1.2;
const BM25_B: f32 = 0.75;
const STACK_LOWER_BUF_BYTES: usize = 64;
const MAX_CJK_QUERY_BYTES: usize = 192;
const MAX_RAW_SUBTOKENS: usize = MAX_QUERY_TERMS * 4;
const MAX_SCHEMA_INDEX_DEPTH: usize = 6;
const MIN_TRIGRAM_MATCHES: u16 = 2;
const RRF_K: f32 = 20.0;
const RRF_POOL_SIZE: usize = 64;

#[derive(Debug, Clone, Copy)]
struct Posting {
    doc_id: u32,
    weight: f32,
}
#[derive(Debug, Clone, Copy)]
struct TermEntry {
    term_offset: u32,
    posting_start: u32,
    posting_len: u32,
    term_len: u16,
}
#[derive(Debug, Clone, Copy)]
struct ConceptPosting {
    doc_id: u32,
    score: f32,
}
#[derive(Debug, Clone, Copy)]
struct TrigramEntry {
    key: u32,
    posting_start: u32,
    posting_len: u32,
}
#[derive(Debug, Clone, Copy, Default)]
struct DocSlot {
    stamp: u32,
    lexical: f32,
    concept: f32,
    concept_hits: u8,
    req_hits: u8,
    seen_req: u8,
    fused_queued: u8,
}

/// 跨查询复用的世代戳稀疏累加缓冲（预分配后查询严格 0 次堆分配）。
#[derive(Debug, Default)]
pub struct ToolSearchScratch {
    slots: Vec<DocSlot>,
    generation: u32,
    touched: Vec<u32>,
    fused_scores: Vec<f32>,
    fused_docs: Vec<u32>,
    trigram_hits: Vec<u16>,
    trigram_touched: Vec<u32>,
    dense_scores: Vec<f32>,
    rank_buf: Vec<ToolSearchHit>,
}

impl ToolSearchScratch {
    #[must_use]
    pub fn with_capacity(entry_count: usize) -> Self {
        Self {
            slots: vec![DocSlot::default(); entry_count],
            generation: 0,
            touched: Vec::with_capacity(entry_count),
            fused_scores: vec![0.0; entry_count],
            fused_docs: Vec::with_capacity(RRF_POOL_SIZE * 4),
            trigram_hits: vec![0; entry_count],
            trigram_touched: Vec::with_capacity(entry_count),
            dense_scores: vec![0.0; entry_count],
            rank_buf: Vec::with_capacity(RRF_POOL_SIZE),
        }
    }

    fn begin_query(&mut self, n: usize) {
        if self.slots.len() < n {
            self.slots.resize(n, DocSlot::default());
        }
        if self.fused_scores.len() < n {
            self.fused_scores.resize(n, 0.0);
        }
        clear_with_cap(&mut self.touched, n);
        clear_with_cap(&mut self.fused_docs, RRF_POOL_SIZE * 4);
        clear_with_cap(&mut self.rank_buf, RRF_POOL_SIZE);
        self.generation = self.generation.wrapping_add(1);
        if self.generation == 0 {
            for s in &mut self.slots {
                s.stamp = 0;
            }
            self.generation = 1;
        }
    }

    #[inline]
    fn touch(&mut self, doc_id: u32) -> Option<&mut DocSlot> {
        let slot = self.slots.get_mut(doc_id as usize)?;
        if slot.stamp != self.generation {
            *slot = DocSlot {
                stamp: self.generation,
                ..DocSlot::default()
            };
            self.touched.push(doc_id);
        }
        Some(slot)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SearchDiagnostics {
    pub relaxed_required: bool,
    pub fuzzy_fallback: bool,
    pub used_dense_semantic: bool,
}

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

#[derive(Debug)]
pub struct ArenaBm25SearchIndex {
    pub registry_revision: u64,
    deferred_doc_count: u32,
    is_deferred: Box<[bool]>,
    term_arena: Box<str>,
    terms: Box<[TermEntry]>,
    postings: Box<[Posting]>,
    concept_offsets: [u32; CONCEPT_COUNT + 1],
    concept_postings: Box<[ConceptPosting]>,
    trigram_entries: Box<[TrigramEntry]>,
    trigram_postings: Box<[u32]>,
    dense: Option<DenseToolEmbeddings>,
}

impl ArenaBm25SearchIndex {
    #[must_use]
    pub fn build(registry: &ToolRegistry) -> Self {
        let total = registry.entries.len();
        let (mut doc_meta, mut is_deferred) = (vec![(0u32, false); total], vec![false; total]);
        type RawPosting = (u32, u8, u16);
        let mut inverted: AHashMap<String, Vec<RawPosting>> = AHashMap::new();
        let mut trigram_map: AHashMap<u32, Vec<u32>> = AHashMap::new();
        let mut concept_buckets: Vec<Vec<(u32, u8)>> =
            (0..CONCEPT_COUNT).map(|_| Vec::new()).collect();
        let (mut doc_terms, mut doc_trigrams): (AHashMap<String, (u8, u16)>, AHashSet<u32>) =
            (AHashMap::new(), AHashSet::new());
        let (mut stem_buf, mut deferred_doc_count, mut total_terms_len) =
            ([0u8; STEM_STACK_BUF_BYTES], 0u32, 0u64);

        for (raw_idx, tool) in registry.entries.iter().enumerate() {
            let desc = tool.descriptor();
            let Ok(doc_id) = u32::try_from(raw_idx) else {
                continue;
            };
            if !desc.exposure.is_deferred() {
                continue;
            }
            is_deferred[raw_idx] = true;
            doc_meta[raw_idx].1 = matches!(desc.source, ToolSource::Mcp { .. });
            deferred_doc_count = deferred_doc_count.saturating_add(1);
            doc_terms.clear();
            doc_trigrams.clear();
            let (mut doc_concepts, mut token_count) = ([0u8; CONCEPT_COUNT], 0u32);

            let mut record_term = |term: &str, bit: u8, count_len: bool| {
                if term.is_empty() || is_stopword(term) {
                    return;
                }
                if let Some(e) = doc_terms.get_mut(term) {
                    e.0 |= bit;
                    e.1 = e.1.saturating_add(1);
                } else {
                    let _prev = doc_terms.insert(term.to_owned(), (bit, 1));
                }
                if count_len {
                    token_count = token_count.saturating_add(1);
                }
            };
            let mut ingest = |text: &str, bit: u8, index_tri: bool| {
                let d = if (bit & (FIELD_NAME_PART | FIELD_SEARCH_HINT | FIELD_SCHEMA_PROP)) != 0 {
                    2u8
                } else {
                    1u8
                };
                split_multilingual_tokens(text, |raw_tok, is_cjk| {
                    if is_cjk {
                        emit_cjk_ngrams(raw_tok, |gram, bg| {
                            record_term(gram, bit, bg);
                            if bg {
                                lookup_concepts(gram, |c| bump_concept(&mut doc_concepts, c, d));
                            }
                        });
                        lookup_cjk_skip_concepts(raw_tok, |c| {
                            bump_concept(&mut doc_concepts, c, d)
                        });
                        return;
                    }
                    with_lower_stack(raw_tok, |lower| {
                        if lower.is_empty() || is_stopword(lower) {
                            return;
                        }
                        record_term(lower, bit, true);
                        lookup_concepts(lower, |c| bump_concept(&mut doc_concepts, c, d));
                        let stem = stem_english_ascii(lower, &mut stem_buf);
                        if stem != lower {
                            record_term(stem, bit, false);
                            lookup_concepts(stem, |c| bump_concept(&mut doc_concepts, c, d));
                        }
                        if index_tri && lower.len() >= 3 && lower.is_ascii() {
                            emit_ascii_trigrams(lower, |tri| {
                                let _ins = doc_trigrams.insert(tri);
                            });
                        }
                    });
                });
            };
            for (text_opt, bit, tri) in [
                (Some(desc.name.as_str()), FIELD_NAME_PART, true),
                (desc.namespace.as_deref(), FIELD_NAME_PART, true),
                (desc.search_hint.as_deref(), FIELD_SEARCH_HINT, true),
                (
                    desc.namespace_description.as_deref(),
                    FIELD_DESCRIPTION,
                    false,
                ),
                (Some(desc.description.as_ref()), FIELD_DESCRIPTION, true),
            ] {
                if let Some(t) = text_opt {
                    ingest(t, bit, tri);
                }
            }
            walk_schema_fields(
                tool.schema_value(),
                MAX_SCHEMA_INDEX_DEPTH,
                0,
                &mut |text, is_prop| {
                    ingest(
                        text,
                        if is_prop {
                            FIELD_SCHEMA_PROP
                        } else {
                            FIELD_DESCRIPTION
                        },
                        is_prop,
                    );
                },
            );
            doc_meta[raw_idx].0 = token_count;
            total_terms_len = total_terms_len.saturating_add(u64::from(token_count));
            for (term, (fm, tf)) in doc_terms.drain() {
                inverted.entry(term).or_default().push((doc_id, fm, tf));
            }
            for (cid, &s) in doc_concepts.iter().enumerate() {
                if s > 0
                    && let Some(b) = concept_buckets.get_mut(cid)
                {
                    b.push((doc_id, s));
                }
            }
            for tri in doc_trigrams.drain() {
                trigram_map.entry(tri).or_default().push(doc_id);
            }
        }

        let avg_dl = if deferred_doc_count > 0 {
            (total_terms_len as f32 / deferred_doc_count as f32).max(1.0)
        } else {
            1.0
        };
        let doc_norm: Vec<f32> = doc_meta
            .iter()
            .map(|&(dl, _)| BM25_K1 * (1.0 - BM25_B + BM25_B * (dl.max(1) as f32 / avg_dl)))
            .collect();
        let n_docs = deferred_doc_count as f32;

        let mut sorted_terms: Vec<(String, Vec<RawPosting>)> = inverted.into_iter().collect();
        sorted_terms.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        let mut term_arena = String::with_capacity(sorted_terms.iter().map(|(t, _)| t.len()).sum());
        let (mut terms, mut postings) = (
            Vec::with_capacity(sorted_terms.len()),
            Vec::with_capacity(sorted_terms.iter().map(|(_, p)| p.len()).sum()),
        );
        for (term, mut plist) in sorted_terms {
            let (Ok(term_offset), Ok(term_len), Ok(posting_start), Ok(posting_len)) = (
                u32::try_from(term_arena.len()),
                u16::try_from(term.len()),
                u32::try_from(postings.len()),
                u32::try_from(plist.len()),
            ) else {
                continue;
            };
            plist.sort_unstable_by_key(|p| p.0);
            let idf = (((n_docs - posting_len as f32 + 0.5) / (posting_len as f32 + 0.5)) + 1.0)
                .ln()
                .max(0.0);
            term_arena.push_str(&term);
            for (doc_id, fm, raw_tf) in plist {
                let (idx, tf) = (doc_id as usize, f32::from(raw_tf));
                let bm25 = idf
                    * ((tf * (BM25_K1 + 1.0))
                        / (tf + doc_norm.get(idx).copied().unwrap_or(BM25_K1)));
                postings.push(Posting {
                    doc_id,
                    weight: bm25 + field_bonus(fm, doc_meta.get(idx).is_some_and(|m| m.1)),
                });
            }
            terms.push(TermEntry {
                term_offset,
                posting_start,
                posting_len,
                term_len,
            });
        }

        let (mut concept_offsets, mut concept_postings) = (
            [0u32; CONCEPT_COUNT + 1],
            Vec::with_capacity(concept_buckets.iter().map(Vec::len).sum()),
        );
        for (cid, bucket) in concept_buckets.into_iter().enumerate() {
            concept_offsets[cid] = u32::try_from(concept_postings.len()).unwrap_or(u32::MAX);
            let df = bucket.len() as f32;
            if df > 0.0 {
                let (idf, start) = (
                    (((n_docs - df + 0.5) / (df + 0.5)) + 1.0).ln().max(0.25),
                    concept_postings.len(),
                );
                for (doc_id, s) in bucket {
                    concept_postings.push(ConceptPosting {
                        doc_id,
                        score: idf * (1.0 + f32::from(s).ln_1p() * 0.45),
                    });
                }
                if let Some(sl) = concept_postings.get_mut(start..) {
                    sl.sort_unstable_by(|a, b| {
                        b.score
                            .partial_cmp(&a.score)
                            .unwrap_or(Ordering::Equal)
                            .then_with(|| a.doc_id.cmp(&b.doc_id))
                    });
                }
            }
        }
        concept_offsets[CONCEPT_COUNT] = u32::try_from(concept_postings.len()).unwrap_or(u32::MAX);

        let max_tri_df = ((deferred_doc_count as usize) * 35 / 100).max(64);
        let mut sorted_tri: Vec<(u32, Vec<u32>)> = trigram_map
            .into_iter()
            .filter(|(_, d)| d.len() <= max_tri_df)
            .collect();
        sorted_tri.sort_unstable_by_key(|(k, _)| *k);
        let (mut trigram_entries, mut trigram_postings) = (
            Vec::with_capacity(sorted_tri.len()),
            Vec::with_capacity(sorted_tri.iter().map(|(_, d)| d.len()).sum()),
        );
        for (key, mut docs) in sorted_tri {
            let (Ok(posting_start), Ok(posting_len)) = (
                u32::try_from(trigram_postings.len()),
                u32::try_from(docs.len()),
            ) else {
                continue;
            };
            docs.sort_unstable();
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
            is_deferred: is_deferred.into_boxed_slice(),
            term_arena: term_arena.into_boxed_str(),
            terms: terms.into_boxed_slice(),
            postings: postings.into_boxed_slice(),
            concept_offsets,
            concept_postings: concept_postings.into_boxed_slice(),
            trigram_entries: trigram_entries.into_boxed_slice(),
            trigram_postings: trigram_postings.into_boxed_slice(),
            dense: None,
        }
    }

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
    #[inline]
    #[must_use]
    pub const fn deferred_doc_count(&self) -> u32 {
        self.deferred_doc_count
    }

    #[inline]
    fn term_str(&self, e: TermEntry) -> Option<&str> {
        self.term_arena
            .get(e.term_offset as usize..e.term_offset as usize + usize::from(e.term_len))
    }
    #[inline]
    fn postings_for(&self, e: TermEntry) -> Option<&[Posting]> {
        self.postings
            .get(e.posting_start as usize..e.posting_start as usize + e.posting_len as usize)
    }
    #[inline]
    fn lookup_exact_term(&self, lower: &str) -> Option<TermEntry> {
        match self
            .terms
            .binary_search_by(|e| self.term_str(*e).map_or(Ordering::Less, |c| c.cmp(lower)))
        {
            Ok(p) => self.terms.get(p).copied(),
            Err(_m) => None,
        }
    }
    fn for_each_prefix_term(
        &self,
        prefix: &str,
        skip_exact: &str,
        mut on_match: impl FnMut(TermEntry),
    ) {
        if prefix.len() < 3 {
            return;
        }
        let start = self
            .terms
            .partition_point(|e| self.term_str(*e).is_none_or(|c| c < prefix));
        let mut expanded = 0usize;
        if let Some(tail) = self.terms.get(start..) {
            for &entry in tail {
                let Some(cand) = self.term_str(entry) else {
                    break;
                };
                if !cand.starts_with(prefix) {
                    break;
                }
                if cand != prefix && cand != skip_exact {
                    on_match(entry);
                    expanded += 1;
                    if expanded >= 24 {
                        break;
                    }
                }
            }
        }
    }
    #[inline]
    fn trigram_docs(&self, key: u32) -> Option<&[u32]> {
        let Ok(pos) = self.trigram_entries.binary_search_by_key(&key, |e| e.key) else {
            return None;
        };
        let e = self.trigram_entries.get(pos)?;
        self.trigram_postings
            .get(e.posting_start as usize..e.posting_start as usize + e.posting_len as usize)
    }

    #[allow(clippy::too_many_arguments)]
    fn score_subtoken(
        &self,
        sub: &str,
        is_cjk: bool,
        scratch: &mut ToolSearchScratch,
        concept_mask: &mut u32,
        req_epoch: u8,
        req_count: usize,
        strict: &mut usize,
    ) {
        if is_cjk {
            let bounded = sub
                .get(..sub.floor_char_boundary(MAX_CJK_QUERY_BYTES.min(sub.len())))
                .unwrap_or(sub);
            emit_cjk_ngrams(bounded, |gram, bg| {
                if is_stopword(gram) {
                    return;
                }
                if let Some(e) = self.lookup_exact_term(gram) {
                    self.accumulate_posting(
                        e,
                        if bg { 1.0 } else { 0.25 },
                        scratch,
                        req_epoch,
                        req_count,
                        strict,
                    );
                }
                if bg {
                    lookup_concepts(gram, |c| {
                        if usize::from(c) < CONCEPT_COUNT {
                            *concept_mask |= 1u32 << c;
                        }
                    });
                }
            });
            lookup_cjk_skip_concepts(bounded, |c| {
                if usize::from(c) < CONCEPT_COUNT {
                    *concept_mask |= 1u32 << c;
                }
            });
            return;
        }
        with_lower_stack(sub, |lower| {
            if lower.is_empty() || is_stopword(lower) {
                return;
            }
            if let Some(e) = self.lookup_exact_term(lower) {
                self.accumulate_posting(e, 1.0, scratch, req_epoch, req_count, strict);
            }
            let mut stem_buf = [0u8; STEM_STACK_BUF_BYTES];
            let stem = stem_english_ascii(lower, &mut stem_buf);
            if stem != lower
                && let Some(e) = self.lookup_exact_term(stem)
            {
                self.accumulate_posting(e, 0.85, scratch, req_epoch, req_count, strict);
            }
            self.for_each_prefix_term(if stem.len() >= 3 { stem } else { lower }, lower, |e| {
                self.accumulate_posting(e, 0.55, scratch, req_epoch, req_count, strict)
            });
            lookup_concepts(lower, |c| {
                if usize::from(c) < CONCEPT_COUNT {
                    *concept_mask |= 1u32 << c;
                }
            });
            if stem != lower {
                lookup_concepts(stem, |c| {
                    if usize::from(c) < CONCEPT_COUNT {
                        *concept_mask |= 1u32 << c;
                    }
                });
            }
        });
    }

    fn accumulate_posting(
        &self,
        entry: TermEntry,
        scale: f32,
        scratch: &mut ToolSearchScratch,
        req_epoch: u8,
        req_count: usize,
        strict: &mut usize,
    ) {
        let Some(postings) = self.postings_for(entry) else {
            return;
        };
        let (gen_id, slots, touched) =
            (scratch.generation, &mut scratch.slots, &mut scratch.touched);
        for &p in postings {
            let Some(slot) = slots.get_mut(p.doc_id as usize) else {
                continue;
            };
            if slot.stamp != gen_id {
                *slot = DocSlot {
                    stamp: gen_id,
                    ..DocSlot::default()
                };
                touched.push(p.doc_id);
            }
            slot.lexical += p.weight * scale;
            if req_epoch != 0 && slot.seen_req != req_epoch {
                slot.seen_req = req_epoch;
                slot.req_hits = slot.req_hits.saturating_add(1);
                if usize::from(slot.req_hits) == req_count {
                    *strict += 1;
                }
            }
        }
    }

    fn fuse_concepts(
        &self,
        concept_mask: u32,
        effective_req: usize,
        scratch: &mut ToolSearchScratch,
    ) -> bool {
        if concept_mask == 0 {
            return false;
        }
        if effective_req == 0 && concept_mask.count_ones() == 1 {
            let cid = concept_mask.trailing_zeros() as usize;
            let Some(postings) = self
                .concept_postings
                .get(self.concept_offsets[cid] as usize..self.concept_offsets[cid + 1] as usize)
            else {
                return false;
            };
            scratch.rank_buf.clear();
            for &cp in postings.iter().take(RRF_POOL_SIZE) {
                if let Some(slot) = scratch.touch(cp.doc_id) {
                    slot.concept = cp.score;
                    slot.concept_hits = 1;
                }
                scratch.rank_buf.push(ToolSearchHit {
                    tool_index: cp.doc_id,
                    score: cp.score,
                });
            }
            if scratch.rank_buf.is_empty() {
                return false;
            }
            fuse_rrf(scratch, 2.4);
            return true;
        }
        let (mut mask, gen_id) = (concept_mask, scratch.generation);
        while mask != 0 {
            let cid = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            if let Some(postings) = self
                .concept_postings
                .get(self.concept_offsets[cid] as usize..self.concept_offsets[cid + 1] as usize)
            {
                for &cp in postings {
                    let slot_opt = if effective_req > 0 {
                        scratch.slots.get_mut(cp.doc_id as usize).filter(|s| {
                            s.stamp == gen_id && usize::from(s.req_hits) >= effective_req
                        })
                    } else {
                        scratch.touch(cp.doc_id)
                    };
                    if let Some(slot) = slot_opt {
                        slot.concept += cp.score;
                        slot.concept_hits = slot.concept_hits.saturating_add(1);
                    }
                }
            }
        }
        rank_and_fuse(scratch, 2.4, effective_req, concept_effective_score)
    }

    fn fuse_trigrams_lazy(
        &self,
        req_subs: &[(&str, bool)],
        opt_subs: &[(&str, bool)],
        effective_req: usize,
        scratch: &mut ToolSearchScratch,
    ) -> bool {
        let n = self.is_deferred.len();
        if scratch.trigram_hits.len() < n {
            scratch.trigram_hits.resize(n, 0);
        }
        clear_with_cap(&mut scratch.trigram_touched, n);
        let mut q_tri = 0u16;
        for &(sub, is_cjk) in req_subs.iter().chain(opt_subs.iter()) {
            if is_cjk || !sub.is_ascii() || sub.len() < 3 || sub.len() > STACK_LOWER_BUF_BYTES {
                continue;
            }
            with_lower_stack(sub, |lower| {
                if !is_stopword(lower) {
                    emit_ascii_trigrams(lower, |key| {
                        q_tri = q_tri.saturating_add(1);
                        if let Some(docs) = self.trigram_docs(key) {
                            for &doc_id in docs {
                                if let Some(slot) = scratch.trigram_hits.get_mut(doc_id as usize) {
                                    if *slot == 0 {
                                        scratch.trigram_touched.push(doc_id);
                                    }
                                    *slot = slot.saturating_add(1);
                                }
                            }
                        }
                    });
                }
            });
        }
        let mut had_hits = false;
        if q_tri >= MIN_TRIGRAM_MATCHES {
            let (denom, gen_id) = (f32::from(q_tri), scratch.generation);
            scratch.rank_buf.clear();
            for &doc_id in &scratch.trigram_touched {
                let idx = doc_id as usize;
                let Some(&hits) = scratch.trigram_hits.get(idx) else {
                    continue;
                };
                if hits < MIN_TRIGRAM_MATCHES
                    || !meets_req(&scratch.slots, idx, gen_id, effective_req)
                {
                    continue;
                }
                let ratio = f32::from(hits) / denom;
                if ratio >= 0.12 {
                    insert_top_k(
                        &mut scratch.rank_buf,
                        ToolSearchHit {
                            tool_index: doc_id,
                            score: ratio,
                        },
                        RRF_POOL_SIZE,
                    );
                }
            }
            if !scratch.rank_buf.is_empty() {
                had_hits = true;
                fuse_rrf(scratch, 0.9);
            }
        }
        for &doc_id in &scratch.trigram_touched {
            if let Some(s) = scratch.trigram_hits.get_mut(doc_id as usize) {
                *s = 0;
            }
        }
        scratch.trigram_touched.clear();
        had_hits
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
        if self.deferred_doc_count == 0
            || registry.is_empty()
            || self.registry_revision != registry.revision
            || self.is_deferred.len() != registry.entries.len()
        {
            return diag;
        }
        let (limit, bounded) = (query.effective_limit(), bound_query_slice(&query.query));
        if bounded.is_empty() {
            return diag;
        }
        if let Some(idx) = registry.find_index_by_str(bounded)
            && self.is_deferred.get(idx).copied() == Some(true)
            && let Ok(ti) = u32::try_from(idx)
        {
            out.push(ToolSearchHit {
                tool_index: ti,
                score: 100.0,
            });
            return diag;
        }
        match parse_query(bounded) {
            ParsedQuery::Select(names) => {
                for name in names {
                    if let Some(idx) = registry.find_index_by_str(name)
                        && self.is_deferred.get(idx).copied() == Some(true)
                        && let Ok(ti) = u32::try_from(idx)
                    {
                        if push_unique_hit(out, ti, 100.0, limit) {
                            break;
                        }
                        continue;
                    }
                    if let Some(ns_indices) = registry.namespace_groups.get(name) {
                        for &ti in ns_indices {
                            if self.is_deferred.get(ti as usize).copied() == Some(true)
                                && push_unique_hit(out, ti, 50.0, limit)
                            {
                                break;
                            }
                        }
                        if out.len() >= limit {
                            break;
                        }
                    }
                }
            }
            ParsedQuery::Prefix(prefix) => {
                if let Some(ns) = prefix
                    .strip_prefix("mcp__")
                    .map(|s| s.trim_end_matches('_'))
                    .filter(|s| !s.contains("__"))
                    && let Some(indices) = registry.namespace_groups.get(ns)
                {
                    for &ti in indices {
                        if self.is_deferred.get(ti as usize).copied() == Some(true)
                            && registry
                                .entries
                                .get(ti as usize)
                                .is_some_and(|t| t.descriptor().name.as_str().starts_with(prefix))
                            && push_unique_hit(out, ti, 50.0, limit)
                        {
                            break;
                        }
                    }
                    if !out.is_empty() {
                        return diag;
                    }
                }
                for (raw_idx, tool) in registry.entries.iter().enumerate() {
                    if self.is_deferred.get(raw_idx).copied() == Some(true)
                        && tool.descriptor().name.as_str().starts_with(prefix)
                        && let Ok(ti) = u32::try_from(raw_idx)
                        && push_unique_hit(out, ti, 50.0, limit)
                    {
                        break;
                    }
                }
            }
            ParsedQuery::Keywords { required, optional } => {
                let n = registry.entries.len();
                scratch.begin_query(n);
                let (mut req_subs, mut opt_subs, mut raw_seen) =
                    (SmallVec::new(), SmallVec::new(), 0usize);
                collect_subtokens(
                    &required,
                    &mut req_subs,
                    MAX_QUERY_TERMS,
                    true,
                    &mut raw_seen,
                );
                collect_subtokens(
                    &optional,
                    &mut opt_subs,
                    MAX_QUERY_TERMS.saturating_sub(req_subs.len()),
                    false,
                    &mut raw_seen,
                );

                let (req_count, mut strict, mut concept_mask) = (req_subs.len(), 0usize, 0u32);
                for (i, &(sub, is_cjk)) in req_subs.iter().enumerate() {
                    self.score_subtoken(
                        sub,
                        is_cjk,
                        scratch,
                        &mut concept_mask,
                        u8::try_from(i + 1).unwrap_or(u8::MAX),
                        req_count,
                        &mut strict,
                    );
                }
                for &(sub, is_cjk) in &opt_subs {
                    self.score_subtoken(sub, is_cjk, scratch, &mut concept_mask, 0, 0, &mut strict);
                }
                let effective_req = if req_count > 0 && strict == 0 {
                    diag.relaxed_required = true;
                    0
                } else {
                    req_count
                };

                let mut had_primary = rank_and_fuse(scratch, 3.0, effective_req, |s| s.lexical);
                had_primary |= self.fuse_concepts(concept_mask, effective_req, scratch);

                if let (Some(dense), Some(q_vec)) = (self.dense.as_ref(), query_embedding)
                    && dense.registry_revision == self.registry_revision
                {
                    if scratch.dense_scores.len() < n {
                        scratch.dense_scores.resize(n, 0.0);
                    }
                    if let Some(sl) = scratch.dense_scores.get_mut(..n) {
                        sl.fill(0.0);
                        dense.score_query_into(q_vec, sl);
                    }
                    diag.used_dense_semantic = true;
                    let gen_id = scratch.generation;
                    scratch.rank_buf.clear();
                    for raw_idx in 0..n {
                        let Some(&score) = scratch.dense_scores.get(raw_idx) else {
                            continue;
                        };
                        if score <= 0.0
                            || self.is_deferred.get(raw_idx).copied() != Some(true)
                            || !meets_req(&scratch.slots, raw_idx, gen_id, effective_req)
                        {
                            continue;
                        }
                        if let Ok(ti) = u32::try_from(raw_idx) {
                            insert_top_k(
                                &mut scratch.rank_buf,
                                ToolSearchHit {
                                    tool_index: ti,
                                    score,
                                },
                                RRF_POOL_SIZE,
                            );
                        }
                    }
                    if !scratch.rank_buf.is_empty() {
                        had_primary = true;
                        fuse_rrf(scratch, 2.8);
                    }
                }

                let had_trigram = if scratch.fused_docs.len() < limit {
                    self.fuse_trigrams_lazy(&req_subs, &opt_subs, effective_req, scratch)
                } else {
                    false
                };
                scratch.rank_buf.clear();
                for &doc_id in &scratch.fused_docs {
                    let (Some(&fused), Some(slot)) = (
                        scratch.fused_scores.get(doc_id as usize),
                        scratch.slots.get(doc_id as usize),
                    ) else {
                        continue;
                    };
                    if fused <= 0.0 {
                        continue;
                    }
                    let tie = (slot.lexical.min(100.0) * 1e-4)
                        + (concept_effective_score(slot).min(50.0) * 1e-5);
                    insert_top_k(
                        &mut scratch.rank_buf,
                        ToolSearchHit {
                            tool_index: doc_id,
                            score: fused + tie,
                        },
                        limit,
                    );
                }
                out.extend_from_slice(&scratch.rank_buf);
                if !out.is_empty() && !had_primary && had_trigram {
                    diag.fuzzy_fallback = true;
                }
            }
        }
        diag
    }
}

fn collect_subtokens<'a>(
    terms: &[&'a str],
    out: &mut SmallVec<[(&'a str, bool); MAX_QUERY_TERMS]>,
    cap: usize,
    dedup: bool,
    raw_seen: &mut usize,
) {
    if cap == 0 || *raw_seen > MAX_RAW_SUBTOKENS {
        return;
    }
    for &term in terms {
        split_multilingual_tokens_bounded(term, |sub, is_cjk| {
            *raw_seen += 1;
            if *raw_seen > MAX_RAW_SUBTOKENS || out.len() >= cap {
                return false;
            }
            if !is_stopword_ignore_ascii_case(sub)
                && (!dedup
                    || !out
                        .iter()
                        .any(|&(s, c)| c == is_cjk && s.eq_ignore_ascii_case(sub)))
            {
                out.push((sub, is_cjk));
            }
            out.len() < cap
        });
        if *raw_seen > MAX_RAW_SUBTOKENS || out.len() >= cap {
            break;
        }
    }
}

#[inline]
fn clear_with_cap<T>(v: &mut Vec<T>, cap: usize) {
    v.clear();
    if v.capacity() < cap {
        v.reserve(cap);
    }
}
#[inline]
fn bump_concept(doc_concepts: &mut [u8; CONCEPT_COUNT], cid: u16, delta: u8) {
    if let Some(s) = doc_concepts.get_mut(usize::from(cid)) {
        *s = s.saturating_add(delta).min(16);
    }
}
#[inline]
fn meets_req(slots: &[DocSlot], idx: usize, gen_id: u32, effective_req: usize) -> bool {
    effective_req == 0
        || slots
            .get(idx)
            .is_some_and(|s| s.stamp == gen_id && usize::from(s.req_hits) >= effective_req)
}
fn rank_and_fuse(
    scratch: &mut ToolSearchScratch,
    weight: f32,
    effective_req: usize,
    mut score_of: impl FnMut(&DocSlot) -> f32,
) -> bool {
    scratch.rank_buf.clear();
    for &doc_id in &scratch.touched {
        let Some(slot) = scratch.slots.get(doc_id as usize) else {
            continue;
        };
        if effective_req > 0 && usize::from(slot.req_hits) < effective_req {
            continue;
        }
        let score = score_of(slot);
        if score > 0.0 {
            insert_top_k(
                &mut scratch.rank_buf,
                ToolSearchHit {
                    tool_index: doc_id,
                    score,
                },
                RRF_POOL_SIZE,
            );
        }
    }
    if scratch.rank_buf.is_empty() {
        return false;
    }
    fuse_rrf(scratch, weight);
    true
}
#[inline]
fn field_bonus(mask: u8, is_mcp: bool) -> f32 {
    (if (mask & FIELD_NAME_PART) != 0 {
        if is_mcp { 12.0 } else { 10.0 }
    } else {
        0.0
    }) + if (mask & FIELD_SEARCH_HINT) != 0 {
        4.0
    } else {
        0.0
    } + if (mask & FIELD_SCHEMA_PROP) != 0 {
        3.0
    } else {
        0.0
    } + if (mask & FIELD_DESCRIPTION) != 0 {
        2.0
    } else {
        0.0
    }
}
#[inline]
fn concept_effective_score(slot: &DocSlot) -> f32 {
    if slot.concept_hits > 1 && slot.concept > 0.0 {
        slot.concept * (1.0 + f32::from(slot.concept_hits - 1) * 0.65)
    } else {
        slot.concept
    }
}
#[inline]
fn push_unique_hit(
    out: &mut SmallVec<[ToolSearchHit; 8]>,
    tool_index: u32,
    score: f32,
    limit: usize,
) -> bool {
    if !out.iter().any(|h| h.tool_index == tool_index) {
        out.push(ToolSearchHit { tool_index, score });
    }
    out.len() >= limit
}
fn fuse_rrf(scratch: &mut ToolSearchScratch, weight: f32) {
    let Some(top) = scratch.rank_buf.first() else {
        return;
    };
    let (max_score, score_scale, gen_id) = (
        top.score.max(f32::EPSILON),
        1.0 / (RRF_K + 1.0),
        scratch.generation,
    );
    for (rank, &hit) in scratch.rank_buf.iter().enumerate() {
        let idx = hit.tool_index as usize;
        let (Some(slot), Some(fused_slot)) = (
            scratch.slots.get_mut(idx),
            scratch.fused_scores.get_mut(idx),
        ) else {
            continue;
        };
        if slot.stamp != gen_id {
            *slot = DocSlot {
                stamp: gen_id,
                ..DocSlot::default()
            };
            scratch.touched.push(hit.tool_index);
        }
        let contrib = weight
            * (0.55 / (RRF_K + (rank as f32) + 1.0) + 0.45 * (hit.score / max_score) * score_scale);
        if slot.fused_queued == 0 {
            slot.fused_queued = 1;
            *fused_slot = contrib;
            scratch.fused_docs.push(hit.tool_index);
        } else {
            *fused_slot += contrib;
        }
    }
}
#[inline]
fn insert_top_k(out: &mut Vec<ToolSearchHit>, item: ToolSearchHit, limit: usize) {
    if limit == 0 {
        return;
    }
    if out.len() >= limit
        && let Some(last) = out.last()
        && (item.score < last.score
            || (item.score == last.score && item.tool_index >= last.tool_index))
    {
        return;
    }
    let pos = out
        .binary_search_by(|e| {
            item.score
                .partial_cmp(&e.score)
                .unwrap_or(Ordering::Equal)
                .then_with(|| e.tool_index.cmp(&item.tool_index))
        })
        .unwrap_or_else(|idx| idx);
    if pos < limit {
        if out.len() == limit {
            let _dropped = out.pop();
        }
        out.insert(pos, item);
    }
}
fn with_lower_stack<R>(raw: &str, f: impl FnOnce(&str) -> R) -> R {
    let mut stack_buf = [0u8; STACK_LOWER_BUF_BYTES];
    if raw.is_ascii()
        && let Some(dst) = stack_buf.get_mut(..raw.len())
    {
        for (d, &s) in dst.iter_mut().zip(raw.as_bytes()) {
            *d = s.to_ascii_lowercase();
        }
        if let Ok(lower) = str::from_utf8(dst) {
            return f(lower);
        }
    }
    let owned = if raw.is_ascii() {
        raw.to_ascii_lowercase()
    } else {
        raw.to_lowercase()
    };
    f(&owned)
}
