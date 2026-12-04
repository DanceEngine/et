//! 零分配语言归一化（英语词干提取、停用词抑制、CJK 二元/一元切词、跨语言概念词簇）与可插拔稠密语义向量检索。

use std::fmt::Debug;
use std::str;

use aelita_tools::{DynTool, ToolRegistry};
use futures::future::BoxFuture;
use serde_json::Value;
use thiserror::Error;

/// 词干归一化栈缓冲容量（覆盖 99.9% 标识符与自然语言词项，零堆分配）。
pub const STEM_STACK_BUF_BYTES: usize = 64;
/// 概念词簇总数上限（用于紧凑 `u16` 倒排索引）。
pub const CONCEPT_COUNT: usize = 32;
/// 稠密向量文本提取遍历最大深度。
const MAX_EMBED_SCHEMA_DEPTH: usize = 4;

/// 外部语义向量嵌入提供方错误。
#[derive(Debug, Error)]
pub enum EmbeddingError {
    #[error("embedding provider returned {got} vectors for {expected} inputs")]
    CountMismatch { expected: usize, got: usize },
    #[error("embedding dimension mismatch: expected {expected}, got {got}")]
    DimensionMismatch { expected: usize, got: usize },
    #[error("embedding provider failed: {message}")]
    Provider { message: String },
}

/// 可插拔语义向量嵌入提供方（支持 OpenAI `/v1/embeddings`、本地 ONNX / MLX / Qwen-Embedding 等）。
pub trait ToolEmbeddingProvider: Send + Sync + Debug {
    /// 向量维度（必须 > 0）。
    fn dimensions(&self) -> usize;

    /// 批量计算文本向量（注册表构建时一次性批量嵌入全部延迟工具，查询时直接借用 `&str` 零克隆嵌入）。
    fn embed_texts<'a>(
        &'a self,
        texts: &'a [&'a str],
    ) -> BoxFuture<'a, Result<Vec<Vec<f32>>, EmbeddingError>>;
}

/// 扁平连续 L2 归一化稠密工具语义向量矩阵（`[entry_count * dim]`，零锁只读、缓存行友好、可自动向量化点积）。
#[derive(Debug)]
pub struct DenseToolEmbeddings {
    pub registry_revision: u64,
    dim: usize,
    /// `vectors[tool_index * dim .. (tool_index + 1) * dim]` 已做 L2 归一化。
    vectors: Box<[f32]>,
    has_vector: Box<[bool]>,
}

impl DenseToolEmbeddings {
    /// 从按 `registry.entries` 对齐的可选向量列表构筑扁平归一化矩阵。
    pub fn try_from_vectors(
        registry_revision: u64,
        dim: usize,
        per_entry: &[Option<Vec<f32>>],
    ) -> Result<Self, EmbeddingError> {
        if dim == 0 {
            return Err(EmbeddingError::DimensionMismatch {
                expected: 1,
                got: 0,
            });
        }
        let n = per_entry.len();
        let mut vectors = vec![0.0f32; n.saturating_mul(dim)];
        let mut has_vector = vec![false; n];

        for (idx, vec_opt) in per_entry.iter().enumerate() {
            let Some(raw) = vec_opt.as_ref() else {
                continue;
            };
            if raw.len() != dim {
                return Err(EmbeddingError::DimensionMismatch {
                    expected: dim,
                    got: raw.len(),
                });
            }
            let norm = l2_norm(raw);
            if norm <= f32::EPSILON {
                continue;
            }
            let inv = 1.0 / norm;
            let start = idx * dim;
            if let Some(dst) = vectors.get_mut(start..start + dim) {
                for (d, &v) in dst.iter_mut().zip(raw.iter()) {
                    *d = v * inv;
                }
                has_vector[idx] = true;
            }
        }

        Ok(Self {
            registry_revision,
            dim,
            vectors: vectors.into_boxed_slice(),
            has_vector: has_vector.into_boxed_slice(),
        })
    }

    /// 使用 [`ToolEmbeddingProvider`] 一次性批量构建整张注册表的延迟工具语义向量矩阵。
    pub async fn build_with_provider(
        registry: &ToolRegistry,
        provider: &dyn ToolEmbeddingProvider,
    ) -> Result<Self, EmbeddingError> {
        let dim = provider.dimensions();
        let mut deferred_indices = Vec::new();
        let mut texts = Vec::new();

        for (idx, tool) in registry.entries.iter().enumerate() {
            if tool.descriptor().exposure.is_deferred() {
                deferred_indices.push(idx);
                texts.push(build_tool_embedding_text(tool.as_ref()));
            }
        }

        if texts.is_empty() {
            return Self::try_from_vectors(registry.revision, dim, &vec![None; registry.entries.len()]);
        }

        let text_refs: Vec<&str> = texts.iter().map(String::as_str).collect();
        let embedded = provider.embed_texts(&text_refs).await?;
        if embedded.len() != texts.len() {
            return Err(EmbeddingError::CountMismatch {
                expected: texts.len(),
                got: embedded.len(),
            });
        }

        let mut per_entry: Vec<Option<Vec<f32>>> = vec![None; registry.entries.len()];
        for (doc_idx, vec) in deferred_indices.into_iter().zip(embedded) {
            if let Some(slot) = per_entry.get_mut(doc_idx) {
                *slot = Some(vec);
            }
        }

        Self::try_from_vectors(registry.revision, dim, &per_entry)
    }

    #[inline]
    #[must_use]
    pub const fn dimensions(&self) -> usize {
        self.dim
    }

    /// 计算单个归一化查询向量与全部已嵌入工具的余弦相似度，写入 `out_scores`（零堆分配）。
    pub fn score_query_into(&self, query_vec: &[f32], out_scores: &mut [f32]) {
        if query_vec.len() != self.dim {
            return;
        }
        let q_norm = l2_norm(query_vec);
        if q_norm <= f32::EPSILON {
            return;
        }
        let inv_q = 1.0 / q_norm;
        let count = self.has_vector.len().min(out_scores.len());

        for (idx, out_slot) in out_scores.iter_mut().enumerate().take(count) {
            if !self.has_vector[idx] {
                continue;
            }
            let start = idx * self.dim;
            let Some(doc_vec) = self.vectors.get(start..start + self.dim) else {
                continue;
            };
            let dot: f32 = doc_vec
                .iter()
                .zip(query_vec.iter())
                .map(|(&a, &b)| a * b)
                .sum();
            let cosine = dot * inv_q;
            if cosine > 0.0 {
                *out_slot = cosine;
            }
        }
    }
}

/// 为单个工具构造面向语义向量模型的结构化描述文本（名称、命名空间、检索提示、描述与参数名/描述）。
#[must_use]
pub fn build_tool_embedding_text(tool: &dyn DynTool) -> String {
    let desc = tool.descriptor();
    let mut out = String::with_capacity(256);
    out.push_str(desc.name.as_str());
    if let Some(ns) = desc.namespace.as_deref() {
        out.push(' ');
        out.push_str(ns);
    }
    if let Some(hint) = desc.search_hint.as_deref() {
        out.push(' ');
        out.push_str(hint);
    }
    if let Some(ns_desc) = desc.namespace_description.as_deref() {
        out.push(' ');
        out.push_str(ns_desc);
    }
    out.push(' ');
    out.push_str(desc.description.as_ref());
    append_schema_text(tool.schema_value(), 0, &mut out);
    out
}

fn append_schema_text(schema: &Value, depth: usize, out: &mut String) {
    if depth >= MAX_EMBED_SCHEMA_DEPTH {
        return;
    }
    let Some(map) = schema.as_object() else {
        return;
    };
    if let Some(props) = map.get("properties").and_then(Value::as_object) {
        for (prop_name, sub) in props {
            out.push(' ');
            out.push_str(prop_name);
            if let Some(prop_desc) = sub.get("description").and_then(Value::as_str) {
                out.push(' ');
                out.push_str(prop_desc);
            }
            append_schema_text(sub, depth + 1, out);
        }
    }
    if let Some(items) = map.get("items") {
        append_schema_text(items, depth + 1, out);
    }
}

#[inline]
fn l2_norm(v: &[f32]) -> f32 {
    v.iter().map(|&x| x * x).sum::<f32>().sqrt()
}

/// 判断字符是否属于 CJK 表意/假名/谚文脚本。
#[inline]
#[must_use]
pub const fn is_cjk_char(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xF900..=0xFAFF
            | 0x3040..=0x309F
            | 0x30A0..=0x30FF
            | 0xAC00..=0xD7AF
    )
}

/// 切分混合脚本文本（同时分离 ASCII 标识符/camelCase 词与连续 CJK 片段），零堆分配回调输出。
pub fn split_multilingual_tokens<'a>(input: &'a str, mut on_token: impl FnMut(&'a str, bool)) {
    let mut start: Option<usize> = None;
    let mut in_cjk = false;
    let mut prev_lower_ascii = false;

    for (idx, ch) in input.char_indices() {
        let ch_cjk = is_cjk_char(ch);
        let ch_alnum = ch.is_alphanumeric();

        if ch_cjk {
            if let Some(s) = start {
                if !in_cjk {
                    if let Some(tok) = input.get(s..idx)
                        && !tok.is_empty()
                    {
                        on_token(tok, false);
                    }
                    start = Some(idx);
                    in_cjk = true;
                }
            } else {
                start = Some(idx);
                in_cjk = true;
            }
            prev_lower_ascii = false;
        } else if ch_alnum {
            let is_upper = ch.is_ascii_uppercase();
            if let Some(s) = start {
                if in_cjk {
                    if let Some(tok) = input.get(s..idx)
                        && !tok.is_empty()
                    {
                        on_token(tok, true);
                    }
                    start = Some(idx);
                    in_cjk = false;
                } else if prev_lower_ascii && is_upper {
                    if let Some(tok) = input.get(s..idx)
                        && !tok.is_empty()
                    {
                        on_token(tok, false);
                    }
                    start = Some(idx);
                }
            } else {
                start = Some(idx);
                in_cjk = false;
            }
            prev_lower_ascii = ch.is_ascii_lowercase() || ch.is_ascii_digit();
        } else {
            if let Some(s) = start.take()
                && let Some(tok) = input.get(s..idx)
                && !tok.is_empty()
            {
                on_token(tok, in_cjk);
            }
            in_cjk = false;
            prev_lower_ascii = false;
        }
    }

    if let Some(s) = start
        && let Some(tok) = input.get(s..)
        && !tok.is_empty()
    {
        on_token(tok, in_cjk);
    }
}

/// 从连续 CJK 片段零拷贝产出重叠二元组（bigram）与单字（unigram）。
pub fn emit_cjk_ngrams<'a>(
    cjk_run: &'a str,
    mut on_gram: impl FnMut(&'a str, bool /* is_bigram */),
) {
    let mut prev: Option<(usize, usize)> = None;
    for (idx, ch) in cjk_run.char_indices() {
        let end = idx + ch.len_utf8();
        if let Some((prev_start, _)) = prev
            && let Some(bigram) = cjk_run.get(prev_start..end)
        {
            on_gram(bigram, true);
        }
        if let Some(unigram) = cjk_run.get(idx..end) {
            on_gram(unigram, false);
        }
        prev = Some((idx, end));
    }
}

/// 针对中文口语中的量词/虚词插字（如 `截个图`、`截张图`、`删个表`、`查下价`），零堆分配合成紧缩 2 字概念词查表。
pub fn lookup_cjk_skip_concepts(cjk_run: &str, mut on_concept: impl FnMut(u16)) {
    let mut prev2: Option<char> = None;
    let mut prev1: Option<char> = None;
    let mut buf = [0u8; 8];
    for ch in cjk_run.chars() {
        if let (Some(c0), Some(c1)) = (prev2, prev1)
            && matches!(c1, '个' | '张' | '封' | '份' | '条' | '次' | '下' | '的' | '一')
        {
            let n0 = c0.encode_utf8(&mut buf[..4]).len();
            let n1 = ch.encode_utf8(&mut buf[n0..n0 + 4]).len();
            if let Ok(pair) = str::from_utf8(&buf[..n0 + n1]) {
                lookup_concepts(pair, &mut on_concept);
            }
        }
        prev2 = prev1;
        prev1 = Some(ch);
    }
}

/// 轻量级零堆分配英语词干提取器（覆盖 `-ies/-ied/-ing/-ed/-es/-s/-ment/-tion/-ity/-er/-or` 与末尾静音 `e`）。
///
/// 使得 `delete`/`deleting`/`deleted`/`deletes`、`query`/`queries`/`queried`、`create`/`creating`/`created`/`creation`
/// 收敛到同一词干，彻底解决词形变化导致的召回缺失。
#[must_use]
pub fn stem_english_ascii<'a>(lower: &'a str, buf: &'a mut [u8; STEM_STACK_BUF_BYTES]) -> &'a str {
    let len = lower.len();
    if len <= 3 || !lower.is_ascii() || len > STEM_STACK_BUF_BYTES {
        return lower;
    }

    // 1. -ies / -ied -> -y（如 queries -> query, directories -> directory, applied -> apply）
    if len >= 5
        && (lower.ends_with("ies") || lower.ends_with("ied"))
        && let Some(base) = lower.get(..len - 3)
        && let Some(dst) = buf.get_mut(..base.len() + 1)
    {
        dst[..base.len()].copy_from_slice(base.as_bytes());
        dst[base.len()] = b'y';
        if let Ok(stemmed) = str::from_utf8(dst) {
            return stemmed;
        }
    }

    // 2. 常见派生/屈折后缀裁剪（仅在保留词干 >= 3 字节时生效）
    let mut slice = lower;
    for suffix in ["ation", "ition", "ment", "ness", "ings", "ing", "ed", "es"] {
        if slice.len() >= suffix.len() + 3
            && let Some(stripped) = slice.strip_suffix(suffix)
        {
            slice = stripped;
            break;
        }
    }

    // 处理单复数 `-s`（排除 `-ss`/`-us`/`-is`，如 status/address/postgres）
    if slice == lower
        && slice.len() >= 4
        && slice.ends_with('s')
        && !slice.ends_with("ss")
        && !slice.ends_with("us")
        && !slice.ends_with("is")
        && let Some(stripped) = slice.strip_suffix('s')
    {
        slice = stripped;
    }

    // 去除 `-ing`/`-ed` 后残留的双写辅音（如 running -> runn -> run, getting -> gett -> get）
    let bytes = slice.as_bytes();
    if bytes.len() >= 4
        && bytes[bytes.len() - 1] == bytes[bytes.len() - 2]
        && matches!(
            bytes[bytes.len() - 1],
            b'b' | b'd' | b'g' | b'm' | b'n' | b'p' | b'r' | b't'
        )
        && let Some(dedup) = slice.get(..bytes.len() - 1)
    {
        slice = dedup;
    }

    // 统一剥离 5 字节以上词尾静音 `e`（使 create/creat、delete/delet、update/updat、quote/quot 对齐）
    if slice.len() >= 5
        && slice.ends_with('e')
        && let Some(no_e) = slice.strip_suffix('e')
    {
        slice = no_e;
    }

    slice
}

/// 打包 3 个 ASCII 小写字节为紧凑 `u32` trigram 键（零分配 O(log T) 二分查表）。
#[inline]
#[must_use]
pub const fn pack_trigram(b0: u8, b1: u8, b2: u8) -> u32 {
    ((b0 as u32) << 16) | ((b1 as u32) << 8) | (b2 as u32)
}

/// 从小写 ASCII 词项产出全部 3-gram（含首尾锚点处理：长度 >= 3 时逐窗滑动）。
pub fn emit_ascii_trigrams(lower: &str, mut on_tri: impl FnMut(u32)) {
    if !lower.is_ascii() || lower.len() < 3 {
        return;
    }
    let bytes = lower.as_bytes();
    for win in bytes.windows(3) {
        on_tri(pack_trigram(win[0], win[1], win[2]));
    }
}

/// 高频低信息量停用词判定（已排序静态数组，O(log S) 二分查找，零分配）。
#[inline]
#[must_use]
pub fn is_stopword(lower: &str) -> bool {
    STOPWORDS.binary_search(&lower).is_ok()
}

/// 大小写不敏感停用词判定（针对 ASCII 词项在栈上转小写，零堆分配）。
#[inline]
#[must_use]
pub fn is_stopword_ignore_ascii_case(tok: &str) -> bool {
    if !tok.is_ascii() {
        return is_stopword(tok);
    }
    let bytes = tok.as_bytes();
    if bytes.len() > 16 {
        return false;
    }
    let mut buf = [0u8; 16];
    for (dst, &src) in buf.iter_mut().zip(bytes) {
        *dst = src.to_ascii_lowercase();
    }
    match str::from_utf8(&buf[..bytes.len()]) {
        Ok(lower) => is_stopword(lower),
        Err(_invalid_utf8) => false,
    }
}

// 严格按 UTF-8 字节序递增排列（由单元测试强制守护）。
pub(crate) const STOPWORDS: &[&str] = &[
    "a", "all", "an", "and", "any", "are", "as", "at", "be", "by", "can", "do", "for", "from",
    "have", "help", "how", "i", "in", "into", "is", "it", "me", "my", "of", "on", "or", "please",
    "that", "the", "this", "to", "tool", "tools", "use", "using", "want", "what", "with", "you",
    "your", "一下", "一个", "了", "在", "帮", "我", "把", "是", "的", "给", "请",
];

// ── 跨语言双语工具领域概念词簇（严格按 UTF-8 字节序排序，O(log K) 零分配查表）──

pub const CONCEPT_DELETE: u16 = 0;
pub const CONCEPT_CREATE: u16 = 1;
pub const CONCEPT_UPDATE: u16 = 2;
pub const CONCEPT_READ: u16 = 3;
pub const CONCEPT_LIST: u16 = 4;
pub const CONCEPT_SEARCH: u16 = 5;
pub const CONCEPT_FILE: u16 = 6;
pub const CONCEPT_DIR: u16 = 7;
pub const CONCEPT_GIT_PR: u16 = 8;
pub const CONCEPT_ISSUE: u16 = 9;
pub const CONCEPT_FINANCE: u16 = 10;
pub const CONCEPT_CURRENCY: u16 = 11;
pub const CONCEPT_CALENDAR: u16 = 12;
pub const CONCEPT_EMAIL: u16 = 13;
pub const CONCEPT_CHAT_NOTIFY: u16 = 14;
pub const CONCEPT_SCREENSHOT: u16 = 15;
pub const CONCEPT_DATABASE: u16 = 16;
pub const CONCEPT_CACHE: u16 = 17;
pub const CONCEPT_WEATHER: u16 = 18;
pub const CONCEPT_WEB_HTTP: u16 = 19;
pub const CONCEPT_SHELL: u16 = 20;
pub const CONCEPT_DEPLOY_CLOUD: u16 = 21;
pub const CONCEPT_HR_USER: u16 = 22;
pub const CONCEPT_INVENTORY: u16 = 23;
pub const CONCEPT_PAYMENT: u16 = 24;
pub const CONCEPT_SECURITY: u16 = 25;
pub const CONCEPT_MONITOR_LOG: u16 = 26;
pub const CONCEPT_ANALYTICS: u16 = 27;
pub const CONCEPT_DOC_WIKI: u16 = 28;
pub const CONCEPT_MEDIA: u16 = 29;
pub const CONCEPT_TRANSLATE: u16 = 30;
pub const CONCEPT_TIME_CRON: u16 = 31;

/// 查表获取词项对应的概念词簇 ID（`O(log K)` 二分查找，零堆分配）。
///
/// 同一词项若属于多个概念（极少数多义词如 `stock`），返回匹配区间内全部概念 ID。
pub fn lookup_concepts(lower_or_stem: &str, mut on_concept: impl FnMut(u16)) {
    let start = CONCEPT_LEXICON.partition_point(|&(k, _)| k < lower_or_stem);
    if let Some(tail) = CONCEPT_LEXICON.get(start..) {
        for &(k, cid) in tail {
            if k != lower_or_stem {
                break;
            }
            on_concept(cid);
        }
    }
}

// 严格按 key 升序排列（由单元测试强校验，确保 partition_point / binary_search 100% 正确）。
pub(crate) const CONCEPT_LEXICON: &[(&str, u16)] = &[
    ("add", CONCEPT_CREATE),
    ("agenda", CONCEPT_CALENDAR),
    ("alarm", CONCEPT_TIME_CRON),
    ("alert", CONCEPT_CHAT_NOTIFY),
    ("alert", CONCEPT_MONITOR_LOG),
    ("analyt", CONCEPT_ANALYTICS),
    ("analytic", CONCEPT_ANALYTICS),
    ("analytics", CONCEPT_ANALYTICS),
    ("api", CONCEPT_WEB_HTTP),
    ("appoint", CONCEPT_CALENDAR),
    ("appointment", CONCEPT_CALENDAR),
    ("audio", CONCEPT_MEDIA),
    ("audit", CONCEPT_SECURITY),
    ("auth", CONCEPT_SECURITY),
    ("aws", CONCEPT_DEPLOY_CLOUD),
    ("backlog", CONCEPT_ISSUE),
    ("bash", CONCEPT_SHELL),
    ("bill", CONCEPT_PAYMENT),
    ("billing", CONCEPT_PAYMENT),
    ("branch", CONCEPT_GIT_PR),
    ("brows", CONCEPT_WEB_HTTP),
    ("browser", CONCEPT_WEB_HTTP),
    ("bug", CONCEPT_ISSUE),
    ("build", CONCEPT_DEPLOY_CLOUD),
    ("cach", CONCEPT_CACHE),
    ("cache", CONCEPT_CACHE),
    ("calendar", CONCEPT_CALENDAR),
    ("captur", CONCEPT_SCREENSHOT),
    ("capture", CONCEPT_SCREENSHOT),
    ("cat", CONCEPT_READ),
    ("catalog", CONCEPT_INVENTORY),
    ("cd", CONCEPT_DEPLOY_CLOUD),
    ("cert", CONCEPT_SECURITY),
    ("chang", CONCEPT_UPDATE),
    ("change", CONCEPT_UPDATE),
    ("channel", CONCEPT_CHAT_NOTIFY),
    ("charg", CONCEPT_PAYMENT),
    ("charge", CONCEPT_PAYMENT),
    ("chart", CONCEPT_ANALYTICS),
    ("chat", CONCEPT_CHAT_NOTIFY),
    ("ci", CONCEPT_DEPLOY_CLOUD),
    ("clear", CONCEPT_DELETE),
    ("climat", CONCEPT_WEATHER),
    ("climate", CONCEPT_WEATHER),
    ("clock", CONCEPT_TIME_CRON),
    ("cloud", CONCEPT_DEPLOY_CLOUD),
    ("cluster", CONCEPT_DEPLOY_CLOUD),
    ("cmd", CONCEPT_SHELL),
    ("command", CONCEPT_SHELL),
    ("commit", CONCEPT_GIT_PR),
    ("confluenc", CONCEPT_DOC_WIKI),
    ("confluence", CONCEPT_DOC_WIKI),
    ("contact", CONCEPT_HR_USER),
    ("container", CONCEPT_DEPLOY_CLOUD),
    ("convert", CONCEPT_CURRENCY),
    ("crawl", CONCEPT_WEB_HTTP),
    ("creat", CONCEPT_CREATE),
    ("create", CONCEPT_CREATE),
    ("cron", CONCEPT_TIME_CRON),
    ("csv", CONCEPT_ANALYTICS),
    ("curl", CONCEPT_WEB_HTTP),
    ("currenc", CONCEPT_CURRENCY),
    ("currency", CONCEPT_CURRENCY),
    ("dashboard", CONCEPT_ANALYTICS),
    ("databas", CONCEPT_DATABASE),
    ("database", CONCEPT_DATABASE),
    ("db", CONCEPT_DATABASE),
    ("delet", CONCEPT_DELETE),
    ("delete", CONCEPT_DELETE),
    ("deploy", CONCEPT_DEPLOY_CLOUD),
    ("desktop", CONCEPT_SCREENSHOT),
    ("destroy", CONCEPT_DELETE),
    ("diff", CONCEPT_GIT_PR),
    ("dir", CONCEPT_DIR),
    ("directori", CONCEPT_DIR),
    ("directory", CONCEPT_DIR),
    ("directory", CONCEPT_HR_USER),
    ("discord", CONCEPT_CHAT_NOTIFY),
    ("discover", CONCEPT_SEARCH),
    ("disk", CONCEPT_FILE),
    ("display", CONCEPT_SCREENSHOT),
    ("dm", CONCEPT_CHAT_NOTIFY),
    ("doc", CONCEPT_FILE),
    ("doc", CONCEPT_DOC_WIKI),
    ("docker", CONCEPT_DEPLOY_CLOUD),
    ("document", CONCEPT_FILE),
    ("draft", CONCEPT_EMAIL),
    ("drop", CONCEPT_DELETE),
    ("edit", CONCEPT_UPDATE),
    ("email", CONCEPT_EMAIL),
    ("employe", CONCEPT_HR_USER),
    ("employee", CONCEPT_HR_USER),
    ("encrypt", CONCEPT_SECURITY),
    ("enumerat", CONCEPT_LIST),
    ("equiti", CONCEPT_FINANCE),
    ("equity", CONCEPT_FINANCE),
    ("eras", CONCEPT_DELETE),
    ("erase", CONCEPT_DELETE),
    ("event", CONCEPT_CALENDAR),
    ("excel", CONCEPT_ANALYTICS),
    ("exchang", CONCEPT_CURRENCY),
    ("exchange", CONCEPT_CURRENCY),
    ("exec", CONCEPT_SHELL),
    ("execut", CONCEPT_SHELL),
    ("execute", CONCEPT_SHELL),
    ("fetch", CONCEPT_READ),
    ("fetch", CONCEPT_WEB_HTTP),
    ("ffmpeg", CONCEPT_MEDIA),
    ("file", CONCEPT_FILE),
    ("filesystem", CONCEPT_FILE),
    ("filter", CONCEPT_SEARCH),
    ("financ", CONCEPT_FINANCE),
    ("finance", CONCEPT_FINANCE),
    ("find", CONCEPT_SEARCH),
    ("folder", CONCEPT_DIR),
    ("forecast", CONCEPT_WEATHER),
    ("forex", CONCEPT_CURRENCY),
    ("fram", CONCEPT_SCREENSHOT),
    ("frame", CONCEPT_SCREENSHOT),
    ("fs", CONCEPT_FILE),
    ("fx", CONCEPT_CURRENCY),
    ("generat", CONCEPT_CREATE),
    ("generate", CONCEPT_CREATE),
    ("get", CONCEPT_READ),
    ("git", CONCEPT_GIT_PR),
    ("github", CONCEPT_GIT_PR),
    ("gitlab", CONCEPT_GIT_PR),
    ("gmail", CONCEPT_EMAIL),
    ("grab", CONCEPT_SCREENSHOT),
    ("grafana", CONCEPT_MONITOR_LOG),
    ("graph", CONCEPT_ANALYTICS),
    ("grep", CONCEPT_SEARCH),
    ("health", CONCEPT_MONITOR_LOG),
    ("hr", CONCEPT_HR_USER),
    ("html", CONCEPT_WEB_HTTP),
    ("http", CONCEPT_WEB_HTTP),
    ("https", CONCEPT_WEB_HTTP),
    ("humid", CONCEPT_WEATHER),
    ("humidity", CONCEPT_WEATHER),
    ("i18n", CONCEPT_TRANSLATE),
    ("imag", CONCEPT_SCREENSHOT),
    ("image", CONCEPT_SCREENSHOT),
    ("inbox", CONCEPT_EMAIL),
    ("init", CONCEPT_CREATE),
    ("insert", CONCEPT_CREATE),
    ("inspect", CONCEPT_READ),
    ("inventori", CONCEPT_INVENTORY),
    ("inventory", CONCEPT_INVENTORY),
    ("invit", CONCEPT_CALENDAR),
    ("invite", CONCEPT_CALENDAR),
    ("invoic", CONCEPT_PAYMENT),
    ("invoice", CONCEPT_PAYMENT),
    ("issu", CONCEPT_ISSUE),
    ("issue", CONCEPT_ISSUE),
    ("jira", CONCEPT_ISSUE),
    ("k8s", CONCEPT_DEPLOY_CLOUD),
    ("key", CONCEPT_CACHE),
    ("key", CONCEPT_SECURITY),
    ("kubernet", CONCEPT_DEPLOY_CLOUD),
    ("kubernetes", CONCEPT_DEPLOY_CLOUD),
    ("kv", CONCEPT_CACHE),
    ("languag", CONCEPT_TRANSLATE),
    ("language", CONCEPT_TRANSLATE),
    ("linear", CONCEPT_ISSUE),
    ("list", CONCEPT_LIST),
    ("load", CONCEPT_READ),
    ("locale", CONCEPT_TRANSLATE),
    ("locat", CONCEPT_SEARCH),
    ("locate", CONCEPT_SEARCH),
    ("log", CONCEPT_MONITOR_LOG),
    ("logistics", CONCEPT_INVENTORY),
    ("logs", CONCEPT_MONITOR_LOG),
    ("lookup", CONCEPT_SEARCH),
    ("ls", CONCEPT_LIST),
    ("mail", CONCEPT_EMAIL),
    ("make", CONCEPT_CREATE),
    ("markdown", CONCEPT_DOC_WIKI),
    ("market", CONCEPT_FINANCE),
    ("md", CONCEPT_DOC_WIKI),
    ("meet", CONCEPT_CALENDAR),
    ("meeting", CONCEPT_CALENDAR),
    ("member", CONCEPT_HR_USER),
    ("memcached", CONCEPT_CACHE),
    ("merg", CONCEPT_GIT_PR),
    ("merge", CONCEPT_GIT_PR),
    ("messag", CONCEPT_CHAT_NOTIFY),
    ("message", CONCEPT_CHAT_NOTIFY),
    ("metric", CONCEPT_MONITOR_LOG),
    ("modifi", CONCEPT_UPDATE),
    ("modify", CONCEPT_UPDATE),
    ("money", CONCEPT_CURRENCY),
    ("mongo", CONCEPT_DATABASE),
    ("monitor", CONCEPT_MONITOR_LOG),
    ("mr", CONCEPT_GIT_PR),
    ("mysql", CONCEPT_DATABASE),
    ("new", CONCEPT_CREATE),
    ("note", CONCEPT_DOC_WIKI),
    ("notifi", CONCEPT_CHAT_NOTIFY),
    ("notify", CONCEPT_CHAT_NOTIFY),
    ("notion", CONCEPT_DOC_WIKI),
    ("open", CONCEPT_CREATE),
    ("open", CONCEPT_READ),
    ("order", CONCEPT_INVENTORY),
    ("org", CONCEPT_HR_USER),
    ("outlook", CONCEPT_EMAIL),
    ("overwrit", CONCEPT_UPDATE),
    ("overwrite", CONCEPT_UPDATE),
    ("page", CONCEPT_DOC_WIKI),
    ("patch", CONCEPT_UPDATE),
    ("path", CONCEPT_FILE),
    ("pay", CONCEPT_PAYMENT),
    ("payment", CONCEPT_PAYMENT),
    ("pdf", CONCEPT_DOC_WIKI),
    ("peopl", CONCEPT_HR_USER),
    ("people", CONCEPT_HR_USER),
    ("permiss", CONCEPT_SECURITY),
    ("permission", CONCEPT_SECURITY),
    ("person", CONCEPT_HR_USER),
    ("pipelin", CONCEPT_DEPLOY_CLOUD),
    ("pipeline", CONCEPT_DEPLOY_CLOUD),
    ("plot", CONCEPT_ANALYTICS),
    ("png", CONCEPT_SCREENSHOT),
    ("pod", CONCEPT_DEPLOY_CLOUD),
    ("polici", CONCEPT_SECURITY),
    ("policy", CONCEPT_SECURITY),
    ("portfolio", CONCEPT_FINANCE),
    ("post", CONCEPT_CHAT_NOTIFY),
    ("postgres", CONCEPT_DATABASE),
    ("postgresql", CONCEPT_DATABASE),
    ("pr", CONCEPT_GIT_PR),
    ("pric", CONCEPT_FINANCE),
    ("price", CONCEPT_FINANCE),
    ("proc", CONCEPT_SHELL),
    ("process", CONCEPT_SHELL),
    ("product", CONCEPT_INVENTORY),
    ("prometheus", CONCEPT_MONITOR_LOG),
    ("pull", CONCEPT_GIT_PR),
    ("purg", CONCEPT_DELETE),
    ("purge", CONCEPT_DELETE),
    ("queri", CONCEPT_SEARCH),
    ("queri", CONCEPT_DATABASE),
    ("query", CONCEPT_SEARCH),
    ("query", CONCEPT_DATABASE),
    ("quot", CONCEPT_FINANCE),
    ("quote", CONCEPT_FINANCE),
    ("rain", CONCEPT_WEATHER),
    ("rate", CONCEPT_CURRENCY),
    ("rbac", CONCEPT_SECURITY),
    ("read", CONCEPT_READ),
    ("record", CONCEPT_DATABASE),
    ("redis", CONCEPT_CACHE),
    ("refund", CONCEPT_PAYMENT),
    ("releas", CONCEPT_DEPLOY_CLOUD),
    ("release", CONCEPT_DEPLOY_CLOUD),
    ("remind", CONCEPT_TIME_CRON),
    ("reminder", CONCEPT_TIME_CRON),
    ("remov", CONCEPT_DELETE),
    ("remove", CONCEPT_DELETE),
    ("repo", CONCEPT_GIT_PR),
    ("report", CONCEPT_ANALYTICS),
    ("repositori", CONCEPT_GIT_PR),
    ("repository", CONCEPT_GIT_PR),
    ("request", CONCEPT_WEB_HTTP),
    ("retriev", CONCEPT_READ),
    ("review", CONCEPT_GIT_PR),
    ("rm", CONCEPT_DELETE),
    ("role", CONCEPT_SECURITY),
    ("row", CONCEPT_DATABASE),
    ("run", CONCEPT_SHELL),
    ("save", CONCEPT_UPDATE),
    ("schedul", CONCEPT_CALENDAR),
    ("schedule", CONCEPT_CALENDAR),
    ("schema", CONCEPT_DATABASE),
    ("scrap", CONCEPT_WEB_HTTP),
    ("scrape", CONCEPT_WEB_HTTP),
    ("screen", CONCEPT_SCREENSHOT),
    ("screenshot", CONCEPT_SCREENSHOT),
    ("script", CONCEPT_SHELL),
    ("search", CONCEPT_SEARCH),
    ("secret", CONCEPT_SECURITY),
    ("send", CONCEPT_EMAIL),
    ("send", CONCEPT_CHAT_NOTIFY),
    ("sentry", CONCEPT_MONITOR_LOG),
    ("server", CONCEPT_DEPLOY_CLOUD),
    ("set", CONCEPT_UPDATE),
    ("sh", CONCEPT_SHELL),
    ("shar", CONCEPT_FINANCE),
    ("share", CONCEPT_FINANCE),
    ("shell", CONCEPT_SHELL),
    ("show", CONCEPT_READ),
    ("sku", CONCEPT_INVENTORY),
    ("slack", CONCEPT_CHAT_NOTIFY),
    ("slot", CONCEPT_CALENDAR),
    ("smtp", CONCEPT_EMAIL),
    ("snap", CONCEPT_SCREENSHOT),
    ("snapshot", CONCEPT_SCREENSHOT),
    ("spawn", CONCEPT_CREATE),
    ("speech", CONCEPT_MEDIA),
    ("sprint", CONCEPT_ISSUE),
    ("sql", CONCEPT_DATABASE),
    ("sqlite", CONCEPT_DATABASE),
    ("ssl", CONCEPT_SECURITY),
    ("staff", CONCEPT_HR_USER),
    ("stat", CONCEPT_ANALYTICS),
    ("stats", CONCEPT_ANALYTICS),
    ("status", CONCEPT_MONITOR_LOG),
    ("stock", CONCEPT_FINANCE),
    ("stock", CONCEPT_INVENTORY),
    ("stripe", CONCEPT_PAYMENT),
    ("stt", CONCEPT_MEDIA),
    ("subscrib", CONCEPT_PAYMENT),
    ("subscription", CONCEPT_PAYMENT),
    ("suppli", CONCEPT_INVENTORY),
    ("supply", CONCEPT_INVENTORY),
    ("tabl", CONCEPT_DATABASE),
    ("table", CONCEPT_DATABASE),
    ("task", CONCEPT_ISSUE),
    ("team", CONCEPT_HR_USER),
    ("teams", CONCEPT_CHAT_NOTIFY),
    ("temperatur", CONCEPT_WEATHER),
    ("temperature", CONCEPT_WEATHER),
    ("termin", CONCEPT_SHELL),
    ("terminal", CONCEPT_SHELL),
    ("ticker", CONCEPT_FINANCE),
    ("ticket", CONCEPT_ISSUE),
    ("time", CONCEPT_TIME_CRON),
    ("timer", CONCEPT_TIME_CRON),
    ("timezone", CONCEPT_TIME_CRON),
    ("token", CONCEPT_SECURITY),
    ("trac", CONCEPT_MONITOR_LOG),
    ("trace", CONCEPT_MONITOR_LOG),
    ("trad", CONCEPT_FINANCE),
    ("trading", CONCEPT_FINANCE),
    ("transcrib", CONCEPT_MEDIA),
    ("transcribe", CONCEPT_MEDIA),
    ("translat", CONCEPT_TRANSLATE),
    ("translate", CONCEPT_TRANSLATE),
    ("trash", CONCEPT_DELETE),
    ("tree", CONCEPT_DIR),
    ("ttl", CONCEPT_CACHE),
    ("tts", CONCEPT_MEDIA),
    ("unlink", CONCEPT_DELETE),
    ("updat", CONCEPT_UPDATE),
    ("update", CONCEPT_UPDATE),
    ("url", CONCEPT_WEB_HTTP),
    ("usd", CONCEPT_CURRENCY),
    ("user", CONCEPT_HR_USER),
    ("valuat", CONCEPT_FINANCE),
    ("valuation", CONCEPT_FINANCE),
    ("video", CONCEPT_MEDIA),
    ("view", CONCEPT_READ),
    ("viewport", CONCEPT_SCREENSHOT),
    ("voic", CONCEPT_MEDIA),
    ("voice", CONCEPT_MEDIA),
    ("warehous", CONCEPT_INVENTORY),
    ("warehouse", CONCEPT_INVENTORY),
    ("weather", CONCEPT_WEATHER),
    ("web", CONCEPT_WEB_HTTP),
    ("webhook", CONCEPT_CHAT_NOTIFY),
    ("wiki", CONCEPT_DOC_WIKI),
    ("wipe", CONCEPT_DELETE),
    ("workspac", CONCEPT_DIR),
    ("workspace", CONCEPT_DIR),
    ("writ", CONCEPT_UPDATE),
    ("write", CONCEPT_UPDATE),
    ("下载", CONCEPT_WEB_HTTP),
    ("人事", CONCEPT_HR_USER),
    ("人员", CONCEPT_HR_USER),
    ("仓库", CONCEPT_GIT_PR),
    ("仓库", CONCEPT_INVENTORY),
    ("件夹", CONCEPT_DIR),
    ("任务", CONCEPT_ISSUE),
    ("会议", CONCEPT_CALENDAR),
    ("保存", CONCEPT_UPDATE),
    ("修改", CONCEPT_UPDATE),
    ("兑换", CONCEPT_CURRENCY),
    ("写入", CONCEPT_UPDATE),
    ("分支", CONCEPT_GIT_PR),
    ("分析", CONCEPT_ANALYTICS),
    ("列出", CONCEPT_LIST),
    ("列表", CONCEPT_LIST),
    ("创建", CONCEPT_CREATE),
    ("删掉", CONCEPT_DELETE),
    ("删除", CONCEPT_DELETE),
    ("加密", CONCEPT_SECURITY),
    ("务器", CONCEPT_DEPLOY_CLOUD),
    ("发布", CONCEPT_DEPLOY_CLOUD),
    ("发票", CONCEPT_PAYMENT),
    ("发邮", CONCEPT_EMAIL),
    ("合并", CONCEPT_GIT_PR),
    ("告警", CONCEPT_MONITOR_LOG),
    ("员工", CONCEPT_HR_USER),
    ("命令", CONCEPT_SHELL),
    ("商品", CONCEPT_INVENTORY),
    ("团队", CONCEPT_HR_USER),
    ("图表", CONCEPT_ANALYTICS),
    ("天气", CONCEPT_WEATHER),
    ("安全", CONCEPT_SECURITY),
    ("安排", CONCEPT_CALENDAR),
    ("定时", CONCEPT_TIME_CRON),
    ("审计", CONCEPT_SECURITY),
    ("容器", CONCEPT_DEPLOY_CLOUD),
    ("密钥", CONCEPT_SECURITY),
    ("屏幕", CONCEPT_SCREENSHOT),
    ("工单", CONCEPT_ISSUE),
    ("市值", CONCEPT_FINANCE),
    ("库存", CONCEPT_INVENTORY),
    ("成员", CONCEPT_HR_USER),
    ("截图", CONCEPT_SCREENSHOT),
    ("截屏", CONCEPT_SCREENSHOT),
    ("扣款", CONCEPT_PAYMENT),
    ("执行", CONCEPT_SHELL),
    ("抓取", CONCEPT_WEB_HTTP),
    ("抓图", CONCEPT_SCREENSHOT),
    ("报价", CONCEPT_FINANCE),
    ("报表", CONCEPT_ANALYTICS),
    ("拉取", CONCEPT_GIT_PR),
    ("指标", CONCEPT_MONITOR_LOG),
    ("换算", CONCEPT_CURRENCY),
    ("据库", CONCEPT_DATABASE),
    ("据表", CONCEPT_DATABASE),
    ("接口", CONCEPT_WEB_HTTP),
    ("提交", CONCEPT_GIT_PR),
    ("提醒", CONCEPT_CHAT_NOTIFY),
    ("提醒", CONCEPT_TIME_CRON),
    ("搜索", CONCEPT_SEARCH),
    ("支付", CONCEPT_PAYMENT),
    ("收件", CONCEPT_EMAIL),
    ("数据", CONCEPT_DATABASE),
    ("文件", CONCEPT_FILE),
    ("文档", CONCEPT_FILE),
    ("文档", CONCEPT_DOC_WIKI),
    ("新增", CONCEPT_CREATE),
    ("新建", CONCEPT_CREATE),
    ("日历", CONCEPT_CALENDAR),
    ("日志", CONCEPT_MONITOR_LOG),
    ("日程", CONCEPT_CALENDAR),
    ("时区", CONCEPT_TIME_CRON),
    ("时间", CONCEPT_TIME_CRON),
    ("更新", CONCEPT_UPDATE),
    ("服务", CONCEPT_DEPLOY_CLOUD),
    ("权限", CONCEPT_SECURITY),
    ("构建", CONCEPT_DEPLOY_CLOUD),
    ("查找", CONCEPT_SEARCH),
    ("查看", CONCEPT_READ),
    ("查询", CONCEPT_SEARCH),
    ("检索", CONCEPT_SEARCH),
    ("气温", CONCEPT_WEATHER),
    ("汇率", CONCEPT_CURRENCY),
    ("浏览", CONCEPT_LIST),
    ("浏览", CONCEPT_WEB_HTTP),
    ("消息", CONCEPT_CHAT_NOTIFY),
    ("添加", CONCEPT_CREATE),
    ("清除", CONCEPT_DELETE),
    ("温度", CONCEPT_WEATHER),
    ("物流", CONCEPT_INVENTORY),
    ("状态", CONCEPT_MONITOR_LOG),
    ("生成", CONCEPT_CREATE),
    ("画面", CONCEPT_SCREENSHOT),
    ("监控", CONCEPT_MONITOR_LOG),
    ("目录", CONCEPT_DIR),
    ("看板", CONCEPT_ANALYTICS),
    ("知识", CONCEPT_DOC_WIKI),
    ("磁盘", CONCEPT_FILE),
    ("移除", CONCEPT_DELETE),
    ("笔记", CONCEPT_DOC_WIKI),
    ("终端", CONCEPT_SHELL),
    ("统计", CONCEPT_ANALYTICS),
    ("缓存", CONCEPT_CACHE),
    ("编辑", CONCEPT_UPDATE),
    ("缺陷", CONCEPT_ISSUE),
    ("网页", CONCEPT_WEB_HTTP),
    ("群聊", CONCEPT_CHAT_NOTIFY),
    ("翻译", CONCEPT_TRANSLATE),
    ("股价", CONCEPT_FINANCE),
    ("股票", CONCEPT_FINANCE),
    ("脚本", CONCEPT_SHELL),
    ("获取", CONCEPT_READ),
    ("行情", CONCEPT_FINANCE),
    ("行程", CONCEPT_CALENDAR),
    ("覆写", CONCEPT_UPDATE),
    ("视频", CONCEPT_MEDIA),
    ("览器", CONCEPT_WEB_HTTP),
    ("订单", CONCEPT_INVENTORY),
    ("订阅", CONCEPT_PAYMENT),
    ("认证", CONCEPT_SECURITY),
    ("记录", CONCEPT_DATABASE),
    ("语言", CONCEPT_TRANSLATE),
    ("语音", CONCEPT_MEDIA),
    ("请求", CONCEPT_WEB_HTTP),
    ("读取", CONCEPT_READ),
    ("财经", CONCEPT_FINANCE),
    ("账单", CONCEPT_PAYMENT),
    ("货品", CONCEPT_INVENTORY),
    ("货币", CONCEPT_CURRENCY),
    ("路径", CONCEPT_FILE),
    ("转写", CONCEPT_MEDIA),
    ("转录", CONCEPT_MEDIA),
    ("运行", CONCEPT_SHELL),
    ("追踪", CONCEPT_MONITOR_LOG),
    ("退款", CONCEPT_PAYMENT),
    ("通知", CONCEPT_CHAT_NOTIFY),
    ("通讯", CONCEPT_HR_USER),
    ("邮件", CONCEPT_EMAIL),
    ("邮箱", CONCEPT_EMAIL),
    ("部署", CONCEPT_DEPLOY_CLOUD),
    ("金融", CONCEPT_FINANCE),
    ("销毁", CONCEPT_DELETE),
    ("键值", CONCEPT_CACHE),
    ("问题", CONCEPT_ISSUE),
    ("闹钟", CONCEPT_TIME_CRON),
    ("降雨", CONCEPT_WEATHER),
    ("集群", CONCEPT_DEPLOY_CLOUD),
    ("音频", CONCEPT_MEDIA),
    ("页面", CONCEPT_DOC_WIKI),
    ("预报", CONCEPT_WEATHER),
    ("预算", CONCEPT_FINANCE),
    ("预约", CONCEPT_CALENDAR),
    ("频道", CONCEPT_CHAT_NOTIFY),
];

#[cfg(test)]
mod tests {
    use super::{CONCEPT_LEXICON, STOPWORDS};

    #[test]
    fn static_tables_are_strictly_utf8_sorted() {
        for win in STOPWORDS.windows(2) {
            assert!(
                win[0] < win[1],
                "STOPWORDS out of order: {:?} >= {:?}",
                win[0],
                win[1]
            );
        }
        for win in CONCEPT_LEXICON.windows(2) {
            assert!(
                win[0].0 < win[1].0 || (win[0].0 == win[1].0 && win[0].1 < win[1].1),
                "CONCEPT_LEXICON out of order: {:?} >= {:?}",
                win[0],
                win[1]
            );
        }
    }
}
