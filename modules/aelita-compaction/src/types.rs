//! 跨版本共享的核心数据结构：模型窗口画像、水位评估、状态追踪、请求与结果契约。

use std::borrow::Cow;
use std::sync::Arc;

use aelita_protocol_serialization::{ReasoningConfig, ToolDefSource};
use aelita_sampler::{Endpoint, RequestOptions};
use aelita_token_estimation::BYTES_PER_TOKEN;
use aelita_types::context::{Context, ConversationItem};
use aelita_types::id::{
    CompactionSummaryText, ContextWindow, DurationMs, EndpointUrl, MaxOutputTokens, ModelId,
    Timestamp, ToolCallId, ToolName,
};
use aelita_types::prompt::SystemPrompt;
use aelita_types::protocol::{ApiProtocol, Usage};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::reconstruct::ReconstructionSnapshot;
use crate::util::guard::{CompactionGuard, RapidRefillTracker};
use crate::util::token::{
    estimate_item_recompact_tokens, estimate_items_tokens, normalize_bpt,
    reseed_tokens_after_compaction, usage_anchor_tokens,
};
use crate::version::CompactionVersion;

/// 压缩的调用意图决定自动熔断、溢出收敛、手动重置和续跑行为。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactionTrigger {
    ThresholdReached,
    ContextOverflow,
    Manual,
    HookRequested,
    ModelSwitch,
}

impl CompactionTrigger {
    #[must_use]
    pub const fn is_auto(self) -> bool {
        match self {
            Self::ThresholdReached | Self::ContextOverflow => true,
            Self::Manual | Self::HookRequested | Self::ModelSwitch => false,
        }
    }
}

/// 已提交的压缩方式；事件映射由消费方负责。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CompactionKind {
    Summary,
    NativeResponses,
    NativeAnthropic,
    Truncation,
}

pub const DEFAULT_OPENAI_MAX_REQUEST_BYTES: u64 = 50 * 1024 * 1024;
pub const DEFAULT_ANTHROPIC_MAX_REQUEST_BYTES: u64 = 30_000_000;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeCompactionCapability {
    #[default]
    None,
    ResponsesTrigger,
    ResponsesEndpoint,
    AnthropicMessages,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelWindowSpec {
    pub model_id: ModelId,
    pub protocol: ApiProtocol,
    pub endpoint_url: EndpointUrl,
    pub context_window: ContextWindow,
    pub max_output_tokens: MaxOutputTokens,
    pub bytes_per_token: u64,
    pub native_compaction: NativeCompactionCapability,
    pub supports_vision: bool,
    pub max_request_bytes: Option<u64>,
    pub compaction_hash: Option<Arc<str>>,
}

impl ModelWindowSpec {
    #[must_use]
    pub fn new(
        model_id: ModelId,
        protocol: ApiProtocol,
        endpoint_url: EndpointUrl,
        context_window: ContextWindow,
        max_output_tokens: MaxOutputTokens,
    ) -> Self {
        Self {
            model_id,
            protocol,
            endpoint_url,
            context_window,
            max_output_tokens,
            bytes_per_token: BYTES_PER_TOKEN,
            native_compaction: NativeCompactionCapability::None,
            supports_vision: true,
            max_request_bytes: None,
            compaction_hash: None,
        }
    }

    #[must_use]
    pub fn effective_max_request_bytes(&self) -> u64 {
        self.max_request_bytes.unwrap_or(match self.protocol {
            ApiProtocol::AnthropicMessages => DEFAULT_ANTHROPIC_MAX_REQUEST_BYTES,
            ApiProtocol::OpenAiResponses | ApiProtocol::OpenAiChatCompletions => {
                DEFAULT_OPENAI_MAX_REQUEST_BYTES
            }
        })
    }

    #[must_use]
    pub fn effective_bytes_per_token(&self) -> u64 {
        normalize_bpt(self.bytes_per_token)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThresholdScope {
    #[default]
    Total,
    BodyAfterPrefix,
}

#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum WindowLevel {
    #[default]
    Ok,
    Prefire,
    Warn,
    Compact,
    Blocked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowStatus {
    pub level: WindowLevel,
    pub active_tokens: u64,
    pub scope_tokens: u64,
    pub effective_window: u64,
    pub hard_effective_window: u64,
    pub compact_threshold: u64,
    pub prefire_threshold: u64,
    pub warn_threshold: u64,
    pub blocking_threshold: u64,
    pub free_tokens: u64,
    pub usage_percent: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageAnchor {
    pub reported_tokens: u64,
    pub covered_item_count: usize,
    pub estimate_at_anchor: u64,
    pub includes_reasoning: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenTracker {
    pub anchor: Option<UsageAnchor>,
    pub prefill_tokens: Option<u64>,
    /// 新窗口首次返回真实用量前，压缩时的估算只是临时基线。
    #[serde(default)]
    pub prefill_estimated: bool,
    pub sampled_through_len: usize,
}

impl TokenTracker {
    pub fn record_response_usage(
        &mut self,
        usage: &Usage,
        covered_item_count: usize,
        estimate_at_anchor: u64,
        includes_reasoning: bool,
    ) {
        let reported_tokens = usage_anchor_tokens(usage);
        if (self.prefill_tokens.is_none() || self.prefill_estimated) && usage.prompt_tokens > 0 {
            self.prefill_estimated = false;
            self.prefill_tokens = Some(usage.prompt_tokens);
        }
        self.anchor = Some(UsageAnchor {
            reported_tokens,
            covered_item_count,
            estimate_at_anchor,
            includes_reasoning,
        });
    }

    pub fn mark_sampled(&mut self, item_count: usize) {
        self.sampled_through_len = self.sampled_through_len.max(item_count);
    }

    pub fn reseed_after_compaction(
        &mut self,
        new_item_count: usize,
        preserved_unsampled_items: usize,
        new_base_estimate: u64,
        pre_compaction_total: u64,
    ) {
        let estimate_at_last = self.anchor.map_or(0, |a| {
            a.estimate_at_anchor
                .saturating_add(pre_compaction_total.saturating_sub(a.reported_tokens))
        });
        let reseeded = reseed_tokens_after_compaction(
            new_base_estimate,
            pre_compaction_total,
            estimate_at_last,
        );
        self.anchor = Some(UsageAnchor {
            reported_tokens: reseeded,
            covered_item_count: new_item_count,
            estimate_at_anchor: new_base_estimate,
            includes_reasoning: true,
        });
        self.prefill_tokens = Some(reseeded);
        self.prefill_estimated = true;
        self.sampled_through_len = new_item_count.saturating_sub(preserved_unsampled_items);
    }

    pub fn mark_context_full(&mut self, context_window: u64, current_item_count: usize) {
        let estimate_at_anchor = self.anchor.map_or(context_window, |a| a.estimate_at_anchor);
        self.anchor = Some(UsageAnchor {
            reported_tokens: context_window,
            covered_item_count: current_item_count,
            estimate_at_anchor,
            includes_reasoning: false,
        });
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelSwitchReason {
    IncompatibleNativeState,
    WindowDownshift,
    CompactionHashChanged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "action", content = "reason", rename_all = "snake_case")]
pub enum ModelSwitchAction {
    None,
    PreCompactPortable(ModelSwitchReason),
}

#[derive(Debug)]
struct TokenEstEntry {
    append_epoch: u64,
    context_version: u64,
    bpt: u64,
    len: usize,
    tokens: u64,
}

#[derive(Debug)]
pub(crate) struct ProjectionScanEntry {
    pub(crate) append_epoch: u64,
    pub(crate) context_version: u64,
    pub(crate) bpt: u64,
    pub(crate) protocol: ApiProtocol,
    pub(crate) endpoint_url: EndpointUrl,
    pub(crate) covered_len: usize,
    pub(crate) estimated_bytes: u64,
    pub(crate) total_tokens: u64,
    pub(crate) has_evictable_b64: bool,
    pub(crate) need_foreign: bool,
    pub(crate) has_tool_result: bool,
    pub(crate) human_turns: usize,
    pub(crate) needs_repair: bool,
}

#[derive(Debug)]
struct RecompactTailEntry {
    append_epoch: u64,
    context_version: u64,
    bpt: u64,
    exclude_reasoning: bool,
    compaction_idx: usize,
    covered_len: usize,
    tail_tokens: u64,
}

/// 单会话压缩运行期可变状态（零锁单所有权，故意不派生 `Clone`）。
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct CompactionState {
    pub context_version: u64,
    pub compaction_count: u32,
    pub overflow_pass: u8,
    pub tracker: TokenTracker,
    pub guard: CompactionGuard,
    pub rapid_refill: RapidRefillTracker,
    pub last_compacted_at: Option<Timestamp>,
    pub last_compaction_hash: Option<Arc<str>>,
    #[serde(skip)]
    token_est_cache: Option<TokenEstEntry>,
    /// 仅对同一会话的相同模型画像跳过已确认不支持的原生路由。
    #[serde(skip)]
    pub(crate) native_fallback: Option<(ModelWindowSpec, NativeCompactionCapability)>,
    #[serde(skip)]
    pub(crate) projection_cache: Option<ProjectionScanEntry>,
    #[serde(skip)]
    recompact_tail_cache: Option<RecompactTailEntry>,
}

impl PartialEq for CompactionState {
    fn eq(&self, other: &Self) -> bool {
        self.context_version == other.context_version
            && self.compaction_count == other.compaction_count
            && self.overflow_pass == other.overflow_pass
            && self.tracker == other.tracker
            && self.guard == other.guard
            && self.rapid_refill == other.rapid_refill
            && self.last_compacted_at == other.last_compacted_at
            && self.last_compaction_hash == other.last_compaction_hash
    }
}

impl Eq for CompactionState {}

impl CompactionState {
    pub(crate) fn native_capability(&self, model: &ModelWindowSpec) -> NativeCompactionCapability {
        self.native_fallback
            .as_ref()
            .filter(|(known, _)| known == model)
            .map_or(model.native_compaction, |(_, route)| *route)
    }

    pub fn on_model_response_ok(
        &mut self,
        usage: Option<&Usage>,
        covered_item_count: usize,
        estimate_at_anchor: u64,
        includes_reasoning: bool,
    ) {
        self.guard.on_model_http_200();
        self.overflow_pass = 0;
        let Some(usage) = usage else { return };
        self.tracker.record_response_usage(
            usage,
            covered_item_count,
            estimate_at_anchor,
            includes_reasoning,
        );
    }

    pub fn on_model_switched(&mut self, prev_window: u64, new_window: u64) {
        if new_window > prev_window {
            self.guard.on_context_budget_improved();
            self.overflow_pass = 0;
        }
    }

    pub fn on_context_rewound(&mut self, new_item_count: usize) {
        self.context_version = self.context_version.saturating_add(1);
        self.overflow_pass = 0;
        self.guard.on_context_budget_improved();
        self.rapid_refill.reset();
        self.invalidate_estimates();
        self.tracker.sampled_through_len = self.tracker.sampled_through_len.min(new_item_count);
    }

    pub(crate) fn invalidate_estimates(&mut self) {
        self.tracker.anchor = None;
        self.tracker.prefill_tokens = None;
        self.tracker.prefill_estimated = false;
        self.invalidate_caches();
    }

    pub(crate) fn record_compaction_committed(
        &mut self,
        tracker: TokenTracker,
        compacted_at: Timestamp,
        compaction_hash: Option<Arc<str>>,
        pass: u8,
        trigger: CompactionTrigger,
        kind: CompactionKind,
    ) {
        self.context_version = self.context_version.saturating_add(1);
        self.compaction_count = self.compaction_count.saturating_add(1);
        self.tracker = tracker;
        self.overflow_pass = pass;
        if trigger == CompactionTrigger::Manual {
            self.rapid_refill.reset();
        } else if trigger.is_auto() {
            self.rapid_refill.record_compaction_committed();
        }
        // 本地截断只改善窗口预算，成功的模型请求还可解除鉴权和额度抑制。
        match kind {
            CompactionKind::Truncation => self.guard.on_context_budget_improved(),
            CompactionKind::Summary
            | CompactionKind::NativeResponses
            | CompactionKind::NativeAnthropic => self.guard.record_success(),
        }
        self.last_compacted_at = Some(compacted_at);
        self.last_compaction_hash = compaction_hash;
        self.invalidate_caches();
    }

    pub fn invalidate_caches(&mut self) {
        self.token_est_cache = None;
        self.projection_cache = None;
        self.recompact_tail_cache = None;
    }

    pub(crate) fn estimate_tokens_readonly(&self, ctx: &Context, bpt: u64) -> u64 {
        let items = ctx.conversations();
        let bpt = normalize_bpt(bpt);
        let cached = self.token_est_cache.as_ref().filter(|cached| {
            cached.append_epoch == ctx.append_epoch()
                && cached.context_version == self.context_version
                && cached.bpt == bpt
                && cached.len <= items.len()
        });
        match cached {
            Some(entry) => entry
                .tokens
                .saturating_add(estimate_items_tokens(items.split_at(entry.len).1, bpt)),
            None => estimate_items_tokens(items, bpt),
        }
    }

    #[must_use]
    pub fn estimate_tokens_cached(&mut self, ctx: &Context, bpt: u64) -> u64 {
        let bpt = normalize_bpt(bpt);
        let total = self.estimate_tokens_readonly(ctx, bpt);
        self.seed_token_cache(ctx, bpt, total);
        total
    }

    #[must_use]
    pub fn peek_tokens_cached(&self, ctx: &Context, bpt: u64) -> Option<u64> {
        let bpt = normalize_bpt(bpt);
        let cached = self.token_est_cache.as_ref()?;
        (cached.append_epoch == ctx.append_epoch()
            && cached.context_version == self.context_version
            && cached.bpt == bpt
            && cached.len == ctx.len())
        .then_some(cached.tokens)
    }

    pub(crate) fn seed_token_cache(&mut self, ctx: &Context, bpt: u64, tokens: u64) {
        self.token_est_cache = Some(TokenEstEntry {
            append_epoch: ctx.append_epoch(),
            context_version: self.context_version,
            bpt: normalize_bpt(bpt),
            len: ctx.len(),
            tokens,
        });
    }

    #[must_use]
    pub fn estimate_recompact_tail_tokens(
        &mut self,
        ctx: &Context,
        bpt: u64,
        exclude_reasoning: bool,
    ) -> Option<u64> {
        let compaction_idx = ctx.last_compaction_index()?;
        let items = ctx.conversations();
        let tail_start = compaction_idx.saturating_add(1);
        let bpt = normalize_bpt(bpt);
        let append_epoch = ctx.append_epoch();
        let context_version = self.context_version;
        let (scan_start, base_tokens) = match self.recompact_tail_cache.as_ref() {
            Some(cached)
                if cached.append_epoch == append_epoch
                    && cached.context_version == context_version
                    && cached.bpt == bpt
                    && cached.exclude_reasoning == exclude_reasoning
                    && cached.compaction_idx == compaction_idx
                    && cached.covered_len >= tail_start
                    && cached.covered_len <= items.len() =>
            {
                (cached.covered_len, cached.tail_tokens)
            }
            Some(_) | None => (tail_start, 0_u64),
        };
        let delta = items.get(scan_start..).map_or(0_u64, |slice| {
            slice.iter().fold(0_u64, |acc, item| {
                acc.saturating_add(estimate_item_recompact_tokens(item, bpt, exclude_reasoning))
            })
        });
        let tail_tokens = base_tokens.saturating_add(delta);
        self.recompact_tail_cache = Some(RecompactTailEntry {
            append_epoch,
            context_version,
            bpt,
            exclude_reasoning,
            compaction_idx,
            covered_len: items.len(),
            tail_tokens,
        });
        Some(tail_tokens)
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct CompactionCarryover {
    pub active_dynamic_tools: Vec<ToolName>,
    pub pending_deferred_calls: Vec<ToolCallId>,
    pub cwd_generation: Option<u64>,
}

impl CompactionCarryover {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.active_dynamic_tools.is_empty()
            && self.pending_deferred_calls.is_empty()
            && self.cwd_generation.is_none()
    }
}

/// 工具目录可同时供会话采样与后台压缩读取，字节数由目录构建方一次计算。
#[derive(Debug)]
pub struct CompactionTools {
    pub defs: Arc<dyn ToolDefSource>,
    pub precomputed_wire_bytes: u64,
}

/// 前台借用，后台按值接收，二者使用相同的路由、缓存键和采样配置。
#[derive(Debug)]
pub struct CompactionTransport {
    pub request_path: Option<String>,
    pub extra_headers: Vec<(String, String)>,
    pub sampler_options: RequestOptions,
    pub reasoning: Option<ReasoningConfig>,
    pub prompt_cache_key: Option<String>,
}

impl Default for CompactionTransport {
    fn default() -> Self {
        Self {
            request_path: None,
            extra_headers: Vec::new(),
            sampler_options: RequestOptions::default(),
            reasoning: Some(ReasoningConfig::Disabled),
            prompt_cache_key: None,
        }
    }
}

#[derive(Debug)]
pub struct PrefireRequest<'a> {
    pub model: &'a ModelWindowSpec,
    pub endpoint: Arc<Endpoint>,
    pub system_prompt: Option<Arc<SystemPrompt>>,
    pub tools: Option<CompactionTools>,
    pub transport: CompactionTransport,
    pub now: Timestamp,
}

#[derive(Debug)]
pub struct CompactionRequest<'a> {
    pub trigger: CompactionTrigger,
    pub model: &'a ModelWindowSpec,
    pub endpoint: &'a Arc<Endpoint>,
    pub system_prompt: Option<&'a SystemPrompt>,
    pub tools: Option<&'a CompactionTools>,
    pub transport: &'a CompactionTransport,
    pub custom_instructions: Option<&'a str>,
    pub carryover: Option<&'a CompactionCarryover>,
    pub reconstruction: Option<&'a ReconstructionSnapshot>,
    pub now: Timestamp,
    pub cancel: CancellationToken,
    pub require_portable_summary: bool,
}

#[derive(Debug, PartialEq)]
pub struct CompactionOutcome {
    pub version: CompactionVersion,
    pub kind: CompactionKind,
    pub before_tokens: u64,
    pub after_tokens: u64,
    pub usage: Usage,
    pub replaced_items: Vec<ConversationItem>,
    pub retained_tail_items: usize,
    pub reconstructed_items: usize,
    pub used_reconstruction_fallback: bool,
    pub duration_ms: DurationMs,
    pub summary: Option<CompactionSummaryText>,
}

#[derive(Debug, PartialEq)]
pub struct ProjectedContext<'a> {
    pub items: Cow<'a, [ConversationItem]>,
    pub repaired_tool_pairs: usize,
    pub stripped_images: usize,
    pub pruned_tool_results: usize,
    pub estimated_bytes: u64,
}

impl CompactionRequest<'_> {
    /// 历史以外的固定输入也会占用同一个模型窗口。
    pub(crate) fn fixed_input_tokens(&self, include_tools: bool) -> u64 {
        let bpt = self.model.effective_bytes_per_token();
        let system = self.system_prompt.map_or(0, |prompt| {
            prompt.segments.iter().fold(0_u64, |total, segment| {
                total.saturating_add((segment.content.len() as u64).div_ceil(bpt))
            })
        });
        let tools = self
            .tools
            .filter(|tools| include_tools && tools.defs.tool_len() > 0)
            .map_or(0, |tools| tools.precomputed_wire_bytes.div_ceil(bpt));
        system.saturating_add(tools)
    }
}
