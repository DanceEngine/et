//! 零分配语言归一化（英语词干提取、停用词抑制、CJK 切词、跨语言概念词簇）与可插拔稠密语义向量检索。

use std::fmt::Debug;
use std::str;

use aelita_tools::{DynTool, ToolRegistry};
use futures::future::BoxFuture;
use serde_json::Value;
use thiserror::Error;

pub const STEM_STACK_BUF_BYTES: usize = 64;
pub const CONCEPT_COUNT: usize = 32;
const MAX_EMBED_SCHEMA_DEPTH: usize = 4;

#[derive(Debug, Error)]
pub enum EmbeddingError {
    #[error("embedding provider returned {got} vectors for {expected} inputs")]
    CountMismatch { expected: usize, got: usize },
    #[error("embedding dimension mismatch: expected {expected}, got {got}")]
    DimensionMismatch { expected: usize, got: usize },
    #[error("embedding provider failed: {message}")]
    Provider { message: String },
}

pub trait ToolEmbeddingProvider: Send + Sync + Debug {
    fn dimensions(&self) -> usize;
    fn embed_texts<'a>(
        &'a self,
        texts: &'a [&'a str],
    ) -> BoxFuture<'a, Result<Vec<Vec<f32>>, EmbeddingError>>;
}

#[derive(Debug)]
pub struct DenseToolEmbeddings {
    pub registry_revision: u64,
    dim: usize,
    vectors: Box<[f32]>,
    has_vector: Box<[bool]>,
}

impl DenseToolEmbeddings {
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
        let (mut vectors, mut has_vector) = (
            vec![0.0f32; per_entry.len().saturating_mul(dim)],
            vec![false; per_entry.len()],
        );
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
            if !norm.is_finite() || norm <= f32::EPSILON {
                continue;
            }
            if let Some(dst) = vectors.get_mut(idx * dim..idx * dim + dim) {
                for (d, &v) in dst.iter_mut().zip(raw) {
                    *d = v / norm;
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

    pub async fn build_with_provider(
        registry: &ToolRegistry,
        provider: &dyn ToolEmbeddingProvider,
    ) -> Result<Self, EmbeddingError> {
        let (dim, mut indices, mut texts) = (provider.dimensions(), Vec::new(), Vec::new());
        for (idx, tool) in registry.entries.iter().enumerate() {
            if tool.descriptor().exposure.is_deferred() {
                indices.push(idx);
                texts.push(build_tool_embedding_text(tool.as_ref()));
            }
        }
        if texts.is_empty() {
            return Self::try_from_vectors(
                registry.revision,
                dim,
                &vec![None; registry.entries.len()],
            );
        }
        let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
        let embedded = provider.embed_texts(&refs).await?;
        if embedded.len() != texts.len() {
            return Err(EmbeddingError::CountMismatch {
                expected: texts.len(),
                got: embedded.len(),
            });
        }
        let mut per_entry: Vec<Option<Vec<f32>>> = vec![None; registry.entries.len()];
        for (doc_idx, vec) in indices.into_iter().zip(embedded) {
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

    pub fn score_query_into(&self, query_vec: &[f32], out_scores: &mut [f32]) {
        if query_vec.len() != self.dim {
            return;
        }
        let q_norm = l2_norm(query_vec);
        if !q_norm.is_finite() || q_norm <= f32::EPSILON {
            return;
        }
        let inv_q = 1.0 / q_norm;
        for (idx, out_slot) in out_scores
            .iter_mut()
            .enumerate()
            .take(self.has_vector.len())
        {
            if !self.has_vector[idx] {
                continue;
            }
            let Some(doc_vec) = self.vectors.get(idx * self.dim..idx * self.dim + self.dim) else {
                continue;
            };
            let cosine = doc_vec
                .iter()
                .zip(query_vec)
                .map(|(&a, &b)| a * b)
                .sum::<f32>()
                * inv_q;
            if cosine.is_finite() && cosine > 0.0 {
                *out_slot = cosine;
            }
        }
    }
}

pub(crate) fn walk_schema_fields<'a>(
    schema: &'a Value,
    max_depth: usize,
    depth: usize,
    on_field: &mut impl FnMut(&'a str, bool),
) {
    if depth >= max_depth {
        return;
    }
    let Some(map) = schema.as_object() else {
        return;
    };
    if let Some(props) = map.get("properties").and_then(Value::as_object) {
        for (name, sub) in props {
            on_field(name, true);
            if let Some(desc) = sub.get("description").and_then(Value::as_str) {
                on_field(desc, false);
            }
            walk_schema_fields(sub, max_depth, depth + 1, on_field);
        }
    }
    if let Some(items) = map.get("items") {
        walk_schema_fields(items, max_depth, depth + 1, on_field);
    }
}

#[must_use]
pub fn build_tool_embedding_text(tool: &dyn DynTool) -> String {
    let (desc, mut out) = (tool.descriptor(), String::with_capacity(256));
    out.push_str(desc.name.as_str());
    for t in [
        desc.namespace.as_deref(),
        desc.search_hint.as_deref(),
        desc.namespace_description.as_deref(),
        Some(desc.description.as_ref()),
    ]
    .into_iter()
    .flatten()
    {
        out.push(' ');
        out.push_str(t);
    }
    walk_schema_fields(
        tool.schema_value(),
        MAX_EMBED_SCHEMA_DEPTH,
        0,
        &mut |s, _| {
            out.push(' ');
            out.push_str(s);
        },
    );
    out
}

#[inline]
fn l2_norm(v: &[f32]) -> f32 {
    v.iter().map(|&x| x * x).sum::<f32>().sqrt()
}
#[inline]
#[must_use]
pub const fn is_cjk_char(ch: char) -> bool {
    matches!(ch as u32, 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0x3040..=0x309F | 0x30A0..=0x30FF | 0xAC00..=0xD7AF)
}
pub fn split_multilingual_tokens<'a>(input: &'a str, mut on_token: impl FnMut(&'a str, bool)) {
    split_multilingual_tokens_bounded(input, |tok, is_cjk| {
        on_token(tok, is_cjk);
        true
    });
}
pub(crate) fn split_multilingual_tokens_bounded<'a>(
    input: &'a str,
    mut on_token: impl FnMut(&'a str, bool) -> bool,
) {
    let (mut start, mut in_cjk, mut prev_lower) = (None, false, false);
    for (idx, ch) in input.char_indices() {
        let ch_cjk = is_cjk_char(ch);
        if ch_cjk || ch.is_alphanumeric() {
            let boundary = start.is_some()
                && (ch_cjk != in_cjk || (!ch_cjk && prev_lower && ch.is_ascii_uppercase()));
            if boundary
                && let Some(s) = start
                && let Some(tok) = input.get(s..idx)
                && !tok.is_empty()
                && !on_token(tok, in_cjk)
            {
                return;
            }
            if boundary || start.is_none() {
                start = Some(idx);
                in_cjk = ch_cjk;
            }
            prev_lower = !ch_cjk && (ch.is_ascii_lowercase() || ch.is_ascii_digit());
        } else {
            if let Some(s) = start.take()
                && let Some(tok) = input.get(s..idx)
                && !tok.is_empty()
                && !on_token(tok, in_cjk)
            {
                return;
            }
            in_cjk = false;
            prev_lower = false;
        }
    }
    if let Some(s) = start
        && let Some(tok) = input.get(s..)
        && !tok.is_empty()
    {
        let _cont = on_token(tok, in_cjk);
    }
}
pub fn emit_cjk_ngrams<'a>(cjk_run: &'a str, mut on_gram: impl FnMut(&'a str, bool)) {
    let mut prev: Option<usize> = None;
    for (idx, ch) in cjk_run.char_indices() {
        let end = idx + ch.len_utf8();
        if let Some(p) = prev
            && let Some(bg) = cjk_run.get(p..end)
        {
            on_gram(bg, true);
        }
        if let Some(ug) = cjk_run.get(idx..end) {
            on_gram(ug, false);
        }
        prev = Some(idx);
    }
}
pub fn lookup_cjk_skip_concepts(cjk_run: &str, mut on_concept: impl FnMut(u16)) {
    let (mut prev2, mut prev1, mut buf) = (None::<char>, None::<char>, [0u8; 8]);
    for ch in cjk_run.chars() {
        if let (Some(c0), Some(c1)) = (prev2, prev1)
            && matches!(
                c1,
                '个' | '张' | '封' | '份' | '条' | '次' | '下' | '的' | '一'
            )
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

#[must_use]
pub fn stem_english_ascii<'a>(lower: &'a str, buf: &'a mut [u8; STEM_STACK_BUF_BYTES]) -> &'a str {
    let len = lower.len();
    if len <= 3 || !lower.is_ascii() || len > STEM_STACK_BUF_BYTES {
        return lower;
    }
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
    let mut slice = lower;
    for suffix in ["ation", "ition", "ment", "ness", "ings", "ing", "ed", "es"] {
        if slice.len() >= suffix.len() + 3
            && let Some(s) = slice.strip_suffix(suffix)
        {
            slice = s;
            break;
        }
    }
    if slice == lower
        && slice.len() >= 4
        && !slice.ends_with("ss")
        && !slice.ends_with("us")
        && !slice.ends_with("is")
        && let Some(s) = slice.strip_suffix('s')
    {
        slice = s;
    }
    let bytes = slice.as_bytes();
    if bytes.len() >= 4
        && bytes[bytes.len() - 1] == bytes[bytes.len() - 2]
        && matches!(
            bytes[bytes.len() - 1],
            b'b' | b'd' | b'g' | b'm' | b'n' | b'p' | b'r' | b't'
        )
        && let Some(d) = slice.get(..bytes.len() - 1)
    {
        slice = d;
    }
    if slice.len() >= 5
        && let Some(no_e) = slice.strip_suffix('e')
    {
        slice = no_e;
    }
    slice
}

#[inline]
#[must_use]
pub const fn pack_trigram(b0: u8, b1: u8, b2: u8) -> u32 {
    ((b0 as u32) << 16) | ((b1 as u32) << 8) | (b2 as u32)
}
pub fn emit_ascii_trigrams(lower: &str, mut on_tri: impl FnMut(u32)) {
    if !lower.is_ascii() || lower.len() < 3 {
        return;
    }
    for win in lower.as_bytes().windows(3) {
        on_tri(pack_trigram(win[0], win[1], win[2]));
    }
}
#[inline]
#[must_use]
pub fn is_stopword(lower: &str) -> bool {
    STOPWORDS.binary_search(&lower).is_ok()
}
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
    for (d, &s) in buf.iter_mut().zip(bytes) {
        *d = s.to_ascii_lowercase();
    }
    match str::from_utf8(&buf[..bytes.len()]) {
        Ok(l) => is_stopword(l),
        Err(_e) => false,
    }
}

pub(crate) const STOPWORDS: &[&str] = &[
    "a", "all", "an", "and", "any", "are", "as", "at", "be", "by", "can", "do", "for", "from",
    "have", "help", "how", "i", "in", "into", "is", "it", "me", "my", "of", "on", "or", "please",
    "that", "the", "this", "to", "tool", "tools", "use", "using", "want", "what", "with", "you",
    "your", "一下", "一个", "了", "在", "帮", "我", "把", "是", "的", "给", "请",
];

macro_rules! define_concepts { ($($name:ident = $val:expr),* $(,)?) => { $(pub const $name: u16 = $val;)* }; }
define_concepts! {
    CONCEPT_DELETE = 0, CONCEPT_CREATE = 1, CONCEPT_UPDATE = 2, CONCEPT_READ = 3, CONCEPT_LIST = 4, CONCEPT_SEARCH = 5,
    CONCEPT_FILE = 6, CONCEPT_DIR = 7, CONCEPT_GIT_PR = 8, CONCEPT_ISSUE = 9, CONCEPT_FINANCE = 10, CONCEPT_CURRENCY = 11,
    CONCEPT_CALENDAR = 12, CONCEPT_EMAIL = 13, CONCEPT_CHAT_NOTIFY = 14, CONCEPT_SCREENSHOT = 15, CONCEPT_DATABASE = 16,
    CONCEPT_CACHE = 17, CONCEPT_WEATHER = 18, CONCEPT_WEB_HTTP = 19, CONCEPT_SHELL = 20, CONCEPT_DEPLOY_CLOUD = 21,
    CONCEPT_HR_USER = 22, CONCEPT_INVENTORY = 23, CONCEPT_PAYMENT = 24, CONCEPT_SECURITY = 25, CONCEPT_MONITOR_LOG = 26,
    CONCEPT_ANALYTICS = 27, CONCEPT_DOC_WIKI = 28, CONCEPT_MEDIA = 29, CONCEPT_TRANSLATE = 30, CONCEPT_TIME_CRON = 31,
}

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

const fn entry_lt(a: (&str, u16), b: (&str, u16)) -> bool {
    let ((ab, bb), mut i) = ((a.0.as_bytes(), b.0.as_bytes()), 0);
    let min_len = if ab.len() < bb.len() {
        ab.len()
    } else {
        bb.len()
    };
    while i < min_len {
        if ab[i] != bb[i] {
            return ab[i] < bb[i];
        }
        i += 1;
    }
    if ab.len() != bb.len() {
        ab.len() < bb.len()
    } else {
        a.1 < b.1
    }
}
const fn sort_lexicon<'a, const N: usize>(raw: &[(&'a str, u16)]) -> [(&'a str, u16); N] {
    let (mut arr, mut i, mut gap) = ([("", 0u16); N], 0, N / 2);
    while i < N && i < raw.len() {
        arr[i] = raw[i];
        i += 1;
    }
    while gap > 0 {
        let mut idx = gap;
        while idx < N {
            let (item, mut j) = (arr[idx], idx);
            while j >= gap && entry_lt(item, arr[j - gap]) {
                arr[j] = arr[j - gap];
                j -= gap;
            }
            arr[j] = item;
            idx += 1;
        }
        gap /= 2;
    }
    arr
}
macro_rules! concept_lexicon {
    ($($cid:ident => [$($w:literal),* $(,)?]),* $(,)?) => {{
        const RAW: &[(&str, u16)] = &[$($(($w, $cid),)*)*];
        const N: usize = RAW.len();
        const SORTED: [(&str, u16); N] = sort_lexicon::<N>(RAW);
        &SORTED
    }};
}

pub(crate) const CONCEPT_LEXICON: &[(&str, u16)] = concept_lexicon! {
    CONCEPT_DELETE => ["clear", "delet", "delete", "destroy", "drop", "eras", "erase", "purg", "purge", "remov", "remove", "rm", "trash", "unlink", "wipe", "删掉", "删除", "清除", "移除", "销毁"],
    CONCEPT_CREATE => ["add", "creat", "create", "generat", "generate", "init", "insert", "make", "new", "open", "spawn", "创建", "新增", "新建", "添加", "生成"],
    CONCEPT_UPDATE => ["chang", "change", "edit", "modifi", "modify", "overwrit", "overwrite", "patch", "save", "set", "updat", "update", "writ", "write", "保存", "修改", "写入", "更新", "编辑", "覆写"],
    CONCEPT_READ => ["cat", "fetch", "get", "inspect", "load", "open", "read", "retriev", "show", "view", "查看", "获取", "读取"],
    CONCEPT_LIST => ["enumerat", "list", "ls", "列出", "列表", "浏览"],
    CONCEPT_SEARCH => ["discover", "filter", "find", "grep", "locat", "locate", "lookup", "queri", "query", "search", "搜索", "查找", "查询", "检索"],
    CONCEPT_FILE => ["disk", "doc", "document", "file", "filesystem", "fs", "path", "文件", "文档", "磁盘", "路径"],
    CONCEPT_DIR => ["dir", "directori", "directory", "folder", "tree", "workspac", "workspace", "件夹", "目录"],
    CONCEPT_GIT_PR => ["branch", "commit", "diff", "git", "github", "gitlab", "merg", "merge", "mr", "pr", "pull", "repo", "repositori", "repository", "review", "仓库", "分支", "合并", "拉取", "提交"],
    CONCEPT_ISSUE => ["backlog", "bug", "issu", "issue", "jira", "linear", "sprint", "task", "ticket", "任务", "工单", "缺陷", "问题"],
    CONCEPT_FINANCE => ["equiti", "equity", "financ", "finance", "market", "portfolio", "pric", "price", "quot", "quote", "shar", "share", "stock", "ticker", "trad", "trading", "valuat", "valuation", "市值", "报价", "股价", "股票", "行情", "财经", "金融", "预算"],
    CONCEPT_CURRENCY => ["convert", "currenc", "currency", "exchang", "exchange", "forex", "fx", "money", "rate", "usd", "兑换", "换算", "汇率", "货币"],
    CONCEPT_CALENDAR => ["agenda", "appoint", "appointment", "calendar", "event", "invit", "invite", "meet", "meeting", "schedul", "schedule", "slot", "会议", "安排", "日历", "日程", "行程", "预约"],
    CONCEPT_EMAIL => ["draft", "email", "gmail", "inbox", "mail", "outlook", "send", "smtp", "发邮", "收件", "邮件", "邮箱"],
    CONCEPT_CHAT_NOTIFY => ["alert", "channel", "chat", "discord", "dm", "messag", "message", "notifi", "notify", "post", "send", "slack", "teams", "webhook", "提醒", "消息", "群聊", "通知", "频道"],
    CONCEPT_SCREENSHOT => ["captur", "capture", "desktop", "display", "fram", "frame", "grab", "imag", "image", "png", "screen", "screenshot", "snap", "snapshot", "viewport", "屏幕", "截图", "截屏", "抓图", "画面"],
    CONCEPT_DATABASE => ["databas", "database", "db", "mongo", "mysql", "postgres", "postgresql", "queri", "query", "record", "row", "schema", "sql", "sqlite", "tabl", "table", "据库", "据表", "数据", "记录"],
    CONCEPT_CACHE => ["cach", "cache", "key", "kv", "memcached", "redis", "ttl", "缓存", "键值"],
    CONCEPT_WEATHER => ["climat", "climate", "forecast", "humid", "humidity", "rain", "temperatur", "temperature", "weather", "天气", "气温", "温度", "降雨", "预报"],
    CONCEPT_WEB_HTTP => ["api", "brows", "browser", "crawl", "curl", "fetch", "html", "http", "https", "request", "scrap", "scrape", "url", "web", "下载", "抓取", "接口", "浏览", "网页", "览器", "请求"],
    CONCEPT_SHELL => ["bash", "cmd", "command", "exec", "execut", "execute", "proc", "process", "run", "script", "sh", "shell", "termin", "terminal", "命令", "执行", "终端", "脚本", "运行"],
    CONCEPT_DEPLOY_CLOUD => ["aws", "build", "cd", "ci", "cloud", "cluster", "container", "deploy", "docker", "k8s", "kubernet", "kubernetes", "pipelin", "pipeline", "pod", "releas", "release", "server", "务器", "发布", "容器", "服务", "构建", "部署", "集群"],
    CONCEPT_HR_USER => ["contact", "directory", "employe", "employee", "hr", "member", "org", "peopl", "people", "person", "staff", "team", "user", "人事", "人员", "员工", "团队", "成员", "通讯"],
    CONCEPT_INVENTORY => ["catalog", "inventori", "inventory", "logistics", "order", "product", "sku", "stock", "suppli", "supply", "warehous", "warehouse", "仓库", "商品", "库存", "物流", "订单", "货品"],
    CONCEPT_PAYMENT => ["bill", "billing", "charg", "charge", "invoic", "invoice", "pay", "payment", "refund", "stripe", "subscrib", "subscription", "发票", "扣款", "支付", "订阅", "账单", "退款"],
    CONCEPT_SECURITY => ["audit", "auth", "cert", "encrypt", "key", "permiss", "permission", "polici", "policy", "rbac", "role", "secret", "ssl", "token", "加密", "安全", "审计", "密钥", "权限", "认证"],
    CONCEPT_MONITOR_LOG => ["alert", "grafana", "health", "log", "logs", "metric", "monitor", "prometheus", "sentry", "status", "trac", "trace", "告警", "指标", "日志", "状态", "监控", "追踪"],
    CONCEPT_ANALYTICS => ["analyt", "analytic", "analytics", "chart", "csv", "dashboard", "excel", "graph", "plot", "report", "stat", "stats", "分析", "图表", "报表", "看板", "统计"],
    CONCEPT_DOC_WIKI => ["confluenc", "confluence", "doc", "markdown", "md", "note", "notion", "page", "pdf", "wiki", "文档", "知识", "笔记", "页面"],
    CONCEPT_MEDIA => ["audio", "ffmpeg", "speech", "stt", "transcrib", "transcribe", "tts", "video", "voic", "voice", "视频", "语音", "转写", "转录", "音频"],
    CONCEPT_TRANSLATE => ["i18n", "languag", "language", "locale", "translat", "translate", "翻译", "语言"],
    CONCEPT_TIME_CRON => ["alarm", "clock", "cron", "remind", "reminder", "time", "timer", "timezone", "定时", "提醒", "时区", "时间", "闹钟"],
};

#[cfg(test)]
mod tests {
    use super::{CONCEPT_LEXICON, STOPWORDS};
    #[test]
    fn static_tables_are_strictly_utf8_sorted() {
        for w in STOPWORDS.windows(2) {
            assert!(w[0] < w[1], "STOPWORDS: {:?} >= {:?}", w[0], w[1]);
        }
        for w in CONCEPT_LEXICON.windows(2) {
            assert!(
                w[0].0 < w[1].0 || (w[0].0 == w[1].0 && w[0].1 < w[1].1),
                "CONCEPT_LEXICON: {:?} >= {:?}",
                w[0],
                w[1]
            );
        }
    }
}
