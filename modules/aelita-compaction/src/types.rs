//! 跨版本共享的核心数据结构：模型窗口画像、水位评估、状态追踪、请求与结果契约。

use std::borrow::Cow;
use std::sync::Arc;

use aelita_events::{CompactionKind, CompactionTrigger};
use aelita_protocol_serialization::ToolDefSource;
use aelita_sampler::{Endpoint, RequestOptions};
use aelita_token_estimation::BYTES_PER_TOKEN;
use aelita_types::context::ConversationItem;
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
use crate::util::token::{normalize_bpt, reseed_tokens_after_compaction, usage_anchor_tokens};
use crate::version::CompactionVersion;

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
        if self.prefill_tokens.is_none() && usage.prompt_tokens > 0 {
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
        self.sampled_through_len = self
            .sampled_through_len
            .min(new_item_count.saturating_sub(preserved_unsampled_items));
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
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ModelSwitchAction {
    None,
    PreCompactPortable { reason: ModelSwitchReason },
}

/// 单会话压缩运行期可变状态（零锁单所有权，故意不派生 `Clone`）。
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionState {
    pub context_version: u64,
    pub compaction_count: u32,
    pub overflow_pass: u8,
    pub tracker: TokenTracker,
    pub guard: CompactionGuard,
    pub rapid_refill: RapidRefillTracker,
    pub last_compacted_at: Option<Timestamp>,
    pub last_compaction_hash: Option<Arc<str>>,
}

impl CompactionState {
    pub fn on_turn_start(&mut self) {
        self.guard.on_turn_start();
    }
    pub fn on_turn_completed(&mut self) {
        self.rapid_refill.on_turn_completed();
    }
    pub fn on_auth_refreshed(&mut self) {
        self.guard.on_auth_refreshed();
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
        if let Some(u) = usage {
            self.tracker.record_response_usage(
                u,
                covered_item_count,
                estimate_at_anchor,
                includes_reasoning,
            );
        }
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
        self.tracker.anchor = None;
        self.tracker.sampled_through_len = self.tracker.sampled_through_len.min(new_item_count);
    }

    pub fn record_compaction_committed(
        &mut self,
        new_item_count: usize,
        preserved_unsampled_items: usize,
        new_base_estimate: u64,
        pre_compaction_total: u64,
        compacted_at: Timestamp,
        compaction_hash: Option<Arc<str>>,
    ) {
        self.context_version = self.context_version.saturating_add(1);
        self.compaction_count = self.compaction_count.saturating_add(1);
        self.tracker.reseed_after_compaction(
            new_item_count,
            preserved_unsampled_items,
            new_base_estimate,
            pre_compaction_total,
        );
        self.guard.record_success();
        self.last_compacted_at = Some(compacted_at);
        self.last_compaction_hash = compaction_hash;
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

fn system_prompt_wire_bytes(prompt: &SystemPrompt) -> u64 {
    prompt
        .segments
        .iter()
        .fold(0_u64, |acc, s| acc.saturating_add(s.content.len() as u64))
}

#[derive(Debug, Clone, Copy)]
pub struct CompactionSystemPrompt<'a> {
    pub prompt: &'a SystemPrompt,
    pub precomputed_wire_bytes: u64,
}
impl<'a> CompactionSystemPrompt<'a> {
    #[must_use]
    pub fn from_frozen(prompt: &'a SystemPrompt) -> Self {
        Self::with_precomputed_bytes(prompt, system_prompt_wire_bytes(prompt))
    }
    #[inline]
    #[must_use]
    pub const fn with_precomputed_bytes(
        prompt: &'a SystemPrompt,
        precomputed_wire_bytes: u64,
    ) -> Self {
        Self {
            prompt,
            precomputed_wire_bytes,
        }
    }
    #[inline]
    #[must_use]
    pub const fn estimated_tokens(&self, bytes_per_token: u64) -> u64 {
        self.precomputed_wire_bytes / normalize_bpt(bytes_per_token)
    }
}

#[derive(Debug, Clone)]
pub struct OwnedCompactionSystemPrompt {
    pub prompt: Arc<SystemPrompt>,
    pub precomputed_wire_bytes: u64,
}
impl OwnedCompactionSystemPrompt {
    #[must_use]
    pub fn from_frozen(prompt: Arc<SystemPrompt>) -> Self {
        let precomputed_wire_bytes = system_prompt_wire_bytes(&prompt);
        Self {
            prompt,
            precomputed_wire_bytes,
        }
    }
    #[inline]
    #[must_use]
    pub fn as_borrowed(&self) -> CompactionSystemPrompt<'_> {
        CompactionSystemPrompt::with_precomputed_bytes(
            self.prompt.as_ref(),
            self.precomputed_wire_bytes,
        )
    }
}

#[derive(Debug, Clone, Copy)]
pub struct CompactionTools<'a> {
    pub defs: &'a dyn ToolDefSource,
    pub precomputed_wire_bytes: u64,
}
impl<'a> CompactionTools<'a> {
    #[inline]
    #[must_use]
    pub const fn with_precomputed_bytes(
        defs: &'a dyn ToolDefSource,
        precomputed_wire_bytes: u64,
    ) -> Self {
        Self {
            defs,
            precomputed_wire_bytes,
        }
    }
    #[inline]
    #[must_use]
    pub const fn estimated_tokens(&self, bytes_per_token: u64) -> u64 {
        self.precomputed_wire_bytes / normalize_bpt(bytes_per_token)
    }
}

#[derive(Debug, Clone)]
pub struct OwnedCompactionTools {
    pub defs: Arc<dyn ToolDefSource>,
    pub precomputed_wire_bytes: u64,
}
impl OwnedCompactionTools {
    #[inline]
    #[must_use]
    pub fn as_borrowed(&self) -> CompactionTools<'_> {
        CompactionTools::with_precomputed_bytes(self.defs.as_ref(), self.precomputed_wire_bytes)
    }
}

#[derive(Debug, Default)]
pub struct CompactionTransport<'a> {
    pub request_path: Option<&'a str>,
    pub extra_headers: &'a [(Arc<str>, Arc<str>)],
    pub sampler_options: Option<&'a RequestOptions>,
}

#[derive(Debug, Default)]
pub struct OwnedCompactionTransport {
    pub request_path: Option<Arc<str>>,
    pub extra_headers: Vec<(Arc<str>, Arc<str>)>,
    pub sampler_options: Option<RequestOptions>,
}

impl OwnedCompactionTransport {
    #[must_use]
    pub fn as_borrowed(&self) -> CompactionTransport<'_> {
        CompactionTransport {
            request_path: self.request_path.as_deref(),
            extra_headers: &self.extra_headers,
            sampler_options: self.sampler_options.as_ref(),
        }
    }
}

#[derive(Debug)]
pub struct PrefireRequest<'a> {
    pub model: &'a ModelWindowSpec,
    pub endpoint: Arc<Endpoint>,
    pub system_prompt: Option<OwnedCompactionSystemPrompt>,
    pub tools: Option<OwnedCompactionTools>,
    pub now: Timestamp,
}

#[derive(Debug)]
pub struct CompactionRequest<'a> {
    pub trigger: CompactionTrigger,
    pub model: &'a ModelWindowSpec,
    pub endpoint: &'a Arc<Endpoint>,
    pub system_prompt: Option<CompactionSystemPrompt<'a>>,
    pub tools: Option<CompactionTools<'a>>,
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
