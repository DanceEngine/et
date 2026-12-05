//! V1 真实上下文压缩策略实现（直连 `aelita-protocol-serialization` 与 `aelita-sampler`）。

use std::fmt::{Debug, Formatter, Result as FmtResult};
use std::sync::Arc;
use std::time::{Duration, Instant};

use aelita_events::{CompactionKind, CompactionTrigger, ModelError, ModelErrorKind};
use aelita_protocol_serialization::{
    InferenceConfig, ReasoningConfig, RequestMode, SerializationRequest, ToolsConfig,
    serialize_request_bytes,
};
use aelita_sampler::{
    ApiErrorCode, CompletedResponse, HttpRequestSpec, ProtocolDecodeContext, RequestId,
    RequestOptions, ResponseDecode, ResponseMode, SamplerEvent, SamplerMailAddr, SamplerRequest,
    TimeoutConfig, TransportError,
};
use aelita_types::anthropic::MessagesContentBlock;
use aelita_types::basic_types::ToolExecOutput;
use aelita_types::context::{
    CompactionItem, CompactionOrigin, Context, ConversationItem, NativeCompaction, SyntheticReason,
};
use aelita_types::id::{CompactionSummaryText, DurationMs, MaxOutputTokens, Timestamp, TokenCount};
use aelita_types::openai::responses::{CompactItem, OutputItem};
use aelita_types::protocol::{ApiProtocol, ReasoningEffort, StopReason, Usage};
use bytes::Bytes;
use futures::future::BoxFuture;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

use crate::error::CompactionError;
use crate::reconstruct::{ContextReconstructor, DefaultContextReconstructor};
use crate::strategy::CompactionStrategy;
use crate::types::{
    CompactionOutcome, CompactionRequest, CompactionState, CompactionTransport, ModelSwitchAction,
    ModelWindowSpec, NativeCompactionCapability, OwnedCompactionSystemPrompt, OwnedCompactionTools,
    OwnedCompactionTransport, PrefireRequest, ProjectedContext, WindowLevel, WindowStatus,
};
use crate::util::fingerprint::fingerprint_items;
use crate::util::grouping::{repair_tool_pairs, synthetic_compaction_user};
use crate::util::guard::{CompactionFailureClass, CompactionGuard, classify_model_error};
use crate::util::projection::{
    HARD_CLEAR_TOOL_PLACEHOLDER, SOFT_TRIM_SEPARATOR, project_context_for_request,
};
use crate::util::summary::{clean_compaction_summary, neutralize_boundary_tags};
use crate::util::token::{
    estimate_active_tokens, estimate_items_tokens, evaluate_window_status,
    reseed_tokens_after_compaction,
};
use crate::util::truncation::build_deterministic_fallback_summary;
use crate::v1::VERSION;
use crate::v1::assemble::{
    AssembleParams, assemble_compacted_context, is_retained_leading_prefix, reconstruct_or_fallback,
};
use crate::v1::config::{LadderStage, TailRetention, V1Config};
use crate::v1::ladder::{
    can_serialize_verbatim_in_place, make_summary_prompt_item, prepare_fitted_input,
    prepare_lossy_input, prepare_verbatim_input,
};
use crate::v1::prefire::{
    PrefireMeta, PrefireReady, PrefireSlot, evaluate_model_switch,
    find_incompatible_native_protocol, select_prefire_prefix_len,
};
use crate::v1::prompt::{
    V1_AUTO_CONTINUE_NOTICE, V1_TAIL_RETENTION_NOTICE, V1SummaryPromptOptions,
    build_v1_summary_prompt,
};
use crate::version::StrategyDescriptor;

pub const V1_SUPPORTED_KINDS: &[CompactionKind] = &[
    CompactionKind::Summary,
    CompactionKind::NativeResponses,
    CompactionKind::NativeAnthropic,
    CompactionKind::Truncation,
];
const RETRY_DELAY_SECS: u64 = 3;
const DEFAULT_DETERMINISTIC_FALLBACK_MIN_BYTES: usize = 20_000;
const DEFAULT_DETERMINISTIC_FALLBACK_MAX_BYTES: usize = 400_000;
const MIN_FALLBACK_SUMMARY_BYTES: u64 = 512;
const MIN_TAIL_RETENTION_CAP_TOKENS: u64 = 256;
const MIN_SUMMARY_ROI_RESERVE_TOKENS: u64 = 384;
const MIN_REASONING_SUMMARY_RESERVE_TOKENS: u64 = 1_024;
const PREFIRE_MIN_PREFIX_DIVISOR: u64 = 3;
const DEFAULT_COMPACTION_IDLE_TIMEOUT: Duration = Duration::from_secs(120);
const DEFAULT_COMPACTION_WAIT_TIMEOUT: Duration = Duration::from_secs(300);
const ANTHROPIC_VERSION_HEADER: (&str, &str) = ("anthropic-version", "2023-06-01");

struct GeneratedCompaction {
    kind: CompactionKind,
    item: CompactionItem,
    summary: Option<CompactionSummaryText>,
    usage: Usage,
}

struct CommitParams {
    new_items: Vec<ConversationItem>,
    new_base_estimate: u64,
    before_tokens: u64,
    unsampled_tail_span: usize,
    retained_tail_items: usize,
    reconstructed_items: usize,
    used_reconstruction_fallback: bool,
    kind: CompactionKind,
    summary: Option<CompactionSummaryText>,
    usage: Usage,
    overflow_pass_after: Option<u8>,
    started_at: Instant,
}

/// 第 1 代生产级上下文压缩策略（无锁、`Send + Sync`，故意不派生 `Clone`）。
pub struct V1CompactionStrategy {
    pub config: V1Config,
    pub sampler: SamplerMailAddr,
    pub reconstructor: Arc<dyn ContextReconstructor>,
    pub stream: bool,
    pub reasoning: Option<ReasoningConfig>,
    pub extra_headers: Arc<[(String, String)]>,
}

impl Debug for V1CompactionStrategy {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.debug_struct("V1CompactionStrategy")
            .field("config", &self.config)
            .field("stream", &self.stream)
            .field("reasoning", &self.reasoning)
            .field("extra_headers", &self.extra_headers)
            .finish_non_exhaustive()
    }
}

impl V1CompactionStrategy {
    #[must_use]
    pub fn new(config: V1Config, sampler: SamplerMailAddr) -> Self {
        Self {
            config,
            sampler,
            reconstructor: Arc::new(DefaultContextReconstructor::new(config.reconstruction)),
            stream: true,
            reasoning: Some(ReasoningConfig::Disabled),
            extra_headers: Arc::from([]),
        }
    }

    fn share_for_prefire(&self) -> Self {
        Self {
            config: self.config,
            sampler: self.sampler.clone(),
            reconstructor: Arc::clone(&self.reconstructor),
            stream: self.stream,
            reasoning: self.reasoning,
            extra_headers: Arc::clone(&self.extra_headers),
        }
    }

    #[must_use]
    pub fn evaluate_model_switch(
        &self,
        ctx: &Context,
        state: &CompactionState,
        prev_model: &ModelWindowSpec,
        next_model: &ModelWindowSpec,
    ) -> ModelSwitchAction {
        evaluate_model_switch(ctx, state, prev_model, next_model, &self.config)
    }

    pub fn try_start_prefire(
        &self,
        ctx: &Context,
        state: &CompactionState,
        request: PrefireRequest<'_>,
    ) -> Result<Option<PrefireSlot>, CompactionError> {
        self.try_start_prefire_with_transport(
            ctx,
            state,
            request,
            OwnedCompactionTransport::default(),
        )
    }

    pub fn try_start_prefire_with_transport(
        &self,
        ctx: &Context,
        state: &CompactionState,
        request: PrefireRequest<'_>,
        transport: OwnedCompactionTransport,
    ) -> Result<Option<PrefireSlot>, CompactionError> {
        let PrefireRequest {
            model,
            endpoint,
            system_prompt,
            tools,
            now,
        } = request;
        self.config.validate()?;
        if !self.config.enabled
            || !self.config.prefire.enabled
            || !state.guard.is_auto_allowed()
            || find_incompatible_native_protocol(ctx.conversations(), model).is_some()
        {
            return Ok(None);
        }
        if let Err(err) = state.rapid_refill.check_allowed() {
            tracing::debug!(error = %err, "skipping prefire due to rapid-refill guard");
            return Ok(None);
        }
        let status = self.evaluate(ctx, state, model);
        if status.active_tokens < status.prefire_threshold || status.level >= WindowLevel::Compact {
            return Ok(None);
        }

        let bpt = model.effective_bytes_per_token();
        let Some(prefix_len) =
            select_prefire_prefix_len(ctx.conversations(), self.config.prefire.split_fraction, bpt)
        else {
            return Ok(None);
        };
        let Some(prefix_slice) = ctx.conversations().get(..prefix_len) else {
            return Ok(None);
        };
        let pre_tokens = estimate_items_tokens(prefix_slice, bpt);
        if pre_tokens.saturating_mul(PREFIRE_MIN_PREFIX_DIVISOR) < status.active_tokens {
            return Ok(None);
        }
        let meta = PrefireMeta {
            context_version: state.context_version,
            prefix_len,
            prefix_fingerprint: fingerprint_items(prefix_slice),
            model_id: model.model_id.clone(),
            protocol: model.protocol,
            endpoint_url: model.endpoint_url.clone(),
            pre_tokens,
        };
        let (mut prefix_ctx, strategy, owned_model) = (
            Context::from_conversations(prefix_slice.to_vec()),
            self.share_for_prefire(),
            model.clone(),
        );
        let (cancel, (tx, rx)) = (CancellationToken::new(), oneshot::channel());
        let task_cancel = cancel.clone();

        tokio::spawn(async move {
            let deadline = strategy
                .config
                .wall_clock_budget()
                .map(|d| Instant::now() + d);
            let req = CompactionRequest {
                trigger: CompactionTrigger::ThresholdReached,
                model: &owned_model,
                endpoint: &endpoint,
                system_prompt: system_prompt
                    .as_ref()
                    .map(OwnedCompactionSystemPrompt::as_borrowed),
                tools: tools.as_ref().map(OwnedCompactionTools::as_borrowed),
                custom_instructions: None,
                carryover: None,
                reconstruction: None,
                now,
                cancel: task_cancel,
                require_portable_summary: false,
            };
            let (borrowed_transport, mut usage) = (transport.as_borrowed(), Usage::default());
            let res = strategy
                .generate_compaction_item(
                    &mut prefix_ctx,
                    &req,
                    &borrowed_transport,
                    pre_tokens,
                    deadline,
                    &mut usage,
                )
                .await
                .map(|g| PrefireReady {
                    kind: g.kind,
                    compaction_item: g.item,
                    summary: g.summary,
                    usage,
                });
            if let Err(_unsent) = tx.send(res) {
                tracing::debug!("prefire receiver dropped before background compaction completed");
            }
        });
        Ok(Some(PrefireSlot::new(meta, rx, cancel)))
    }

    /// 零锁验收并安装后台预压缩产物；`ctx`/`state` 跨 `.await` 独占借用不可变，仅校验一次指纹。
    pub async fn try_install_prefire(
        &self,
        ctx: &mut Context,
        state: &mut CompactionState,
        slot: PrefireSlot,
        request: &CompactionRequest<'_>,
    ) -> Option<CompactionOutcome> {
        let started_at = Instant::now();
        if request.cancel.is_cancelled() || !slot.matches_current(ctx, state, request.model) {
            return None;
        }
        let (meta, ready) = slot
            .take_ready(
                Duration::from_millis(self.config.prefire.wait_timeout_ms),
                &request.cancel,
            )
            .await?;
        if request.cancel.is_cancelled()
            || (request.require_portable_summary && ready.compaction_item.text_summary().is_none())
        {
            return None;
        }

        let bpt = request.model.effective_bytes_per_token();
        let before_tokens = estimate_active_tokens(ctx.conversations(), &state.tracker, bpt);
        let prefix_end = ctx.conversations().get(..meta.prefix_len).map_or(0, |s| {
            s.iter()
                .take_while(|i| is_retained_leading_prefix(i))
                .count()
        });
        let (leading_prefix, _) = ctx.conversations().split_at(prefix_end);
        let (_, live_suffix) = ctx.conversations().split_at(meta.prefix_len);
        let live_suffix_len = live_suffix.len();

        let recon = reconstruct_or_fallback(
            self.reconstructor.as_ref(),
            request.reconstruction,
            request.carryover,
            live_suffix,
            bpt,
            request.now,
        );
        let reconstructed_items = recon.items.len();
        let mut new_items =
            Vec::with_capacity(leading_prefix.len() + live_suffix_len + reconstructed_items + 3);
        new_items.extend_from_slice(leading_prefix);
        new_items.push(ConversationItem::Compaction(ready.compaction_item));

        let mut first_unsampled_pos = None;
        if live_suffix_len > 0 {
            new_items.push(synthetic_compaction_user(
                "notice",
                "tail_retention",
                V1_TAIL_RETENTION_NOTICE,
                SyntheticReason::CompactionMeta,
                request.now,
            ));
            let live_start = new_items.len();
            new_items.extend_from_slice(live_suffix);
            if state.tracker.sampled_through_len < ctx.len() {
                first_unsampled_pos = Some(
                    live_start.saturating_add(
                        state
                            .tracker
                            .sampled_through_len
                            .saturating_sub(meta.prefix_len),
                    ),
                );
            }
        }
        new_items.extend(recon.items);
        if is_auto_trigger(request.trigger)
            && !new_items
                .last()
                .is_some_and(ConversationItem::is_human_user_turn)
        {
            new_items.push(synthetic_compaction_user(
                "notice",
                "auto_continue",
                V1_AUTO_CONTINUE_NOTICE,
                SyntheticReason::AutoContinue,
                request.now,
            ));
        }
        let _repair = repair_tool_pairs(&mut new_items);
        let unsampled_tail_span =
            first_unsampled_pos.map_or(0, |pos| new_items.len().saturating_sub(pos));
        let new_base_estimate = estimate_items_tokens(&new_items, bpt);

        Some(commit_assembled_context(
            ctx,
            state,
            request,
            CommitParams {
                new_items,
                new_base_estimate,
                before_tokens,
                unsampled_tail_span,
                retained_tail_items: live_suffix_len,
                reconstructed_items,
                used_reconstruction_fallback: recon.used_fallback,
                kind: ready.kind,
                summary: ready.summary,
                usage: ready.usage,
                overflow_pass_after: None,
                started_at,
            },
        ))
    }

    async fn execute_compact(
        &self,
        ctx: &mut Context,
        state: &mut CompactionState,
        request: CompactionRequest<'_>,
        transport: &CompactionTransport<'_>,
        usage_out: &mut Usage,
    ) -> Result<CompactionOutcome, CompactionError> {
        if request.cancel.is_cancelled() {
            return Err(CompactionError::Cancelled);
        }
        self.config.validate()?;
        if ctx.is_empty() {
            return Err(CompactionError::NotCompactable {
                reason: "context is empty",
            });
        }
        if let Some(actual_protocol) =
            find_incompatible_native_protocol(ctx.conversations(), request.model)
        {
            return Err(CompactionError::IncompatibleNativeState {
                expected_protocol: request.model.protocol,
                actual_protocol,
            });
        }
        let (is_auto, is_overflow) = (
            is_auto_trigger(request.trigger),
            request.trigger == CompactionTrigger::ContextOverflow,
        );
        if is_auto {
            state.guard.check_auto_allowed()?;
            state.rapid_refill.check_allowed()?;
        }

        let started_at = Instant::now();
        let bpt = request.model.effective_bytes_per_token();
        let before_tokens = estimate_active_tokens(ctx.conversations(), &state.tracker, bpt);
        let next_overflow_pass = if is_overflow {
            let pass = state.overflow_pass.saturating_add(1);
            if pass > self.config.max_overflow_passes {
                state
                    .guard
                    .record_failure(CompactionFailureClass::SizeOrSchema);
                return Err(CompactionError::OverflowConvergenceFailed {
                    pass,
                    before_tokens,
                    after_tokens: before_tokens,
                });
            }
            pass
        } else {
            0
        };

        let deadline = self.config.wall_clock_budget().map(|d| started_at + d);
        let generated = match self
            .generate_compaction_item(ctx, &request, transport, before_tokens, deadline, usage_out)
            .await
        {
            Ok(out) => out,
            Err(err) => {
                if is_auto {
                    record_guard_failure(&mut state.guard, &err);
                }
                return Err(err);
            }
        };

        let eff_win = u64::from(request.model.context_window.into_inner()).saturating_sub(
            u64::from(request.model.max_output_tokens.into_inner())
                .min(self.config.output_reserve_cap),
        );
        let tail_retention = match self.config.tail_retention {
            TailRetention::RecentTurns { max_tokens } if eff_win > 0 => {
                TailRetention::RecentTurns {
                    max_tokens: max_tokens.min((eff_win / 4).max(MIN_TAIL_RETENTION_CAP_TOKENS)),
                }
            }
            other => other,
        };
        let assembled = assemble_compacted_context(AssembleParams {
            original: ctx.conversations(),
            compaction_item: generated.item,
            tail_retention,
            sampled_through_len: state.tracker.sampled_through_len,
            trigger: request.trigger,
            carryover: request.carryover,
            reconstruction_snapshot: request.reconstruction,
            reconstructor: self.reconstructor.as_ref(),
            bytes_per_token: bpt,
            now: request.now,
            tail_unseen_by_summary: false,
        });
        let new_base_estimate = estimate_items_tokens(&assembled.items, bpt);
        let projected_after = reseed_tokens_after_compaction(
            new_base_estimate,
            before_tokens,
            state.tracker.anchor.map_or(0, |a| {
                a.estimate_at_anchor
                    .saturating_add(before_tokens.saturating_sub(a.reported_tokens))
            }),
        );

        if is_overflow
            && next_overflow_pass >= 2
            && self.config.min_overflow_reduction_percent > 0
            && before_tokens > 0
        {
            let saved = before_tokens.saturating_sub(projected_after);
            if u128::from(saved).saturating_mul(100)
                < u128::from(before_tokens)
                    .saturating_mul(u128::from(self.config.min_overflow_reduction_percent))
            {
                state
                    .guard
                    .record_failure(CompactionFailureClass::SizeOrSchema);
                return Err(CompactionError::OverflowConvergenceFailed {
                    pass: next_overflow_pass,
                    before_tokens,
                    after_tokens: projected_after,
                });
            }
        }

        Ok(commit_assembled_context(
            ctx,
            state,
            &request,
            CommitParams {
                new_items: assembled.items,
                new_base_estimate,
                before_tokens,
                unsampled_tail_span: assembled.unsampled_tail_span,
                retained_tail_items: assembled.retained_tail_items,
                reconstructed_items: assembled.reconstructed_items,
                used_reconstruction_fallback: assembled.used_reconstruction_fallback,
                kind: generated.kind,
                summary: generated.summary,
                usage: generated.usage,
                overflow_pass_after: Some(if is_overflow { next_overflow_pass } else { 0 }),
                started_at,
            },
        ))
    }

    pub fn deterministic_truncate_in_place(
        &self,
        ctx: &mut Context,
        state: &mut CompactionState,
        request: &CompactionRequest<'_>,
    ) -> Result<CompactionOutcome, CompactionError> {
        self.config.validate()?;
        if ctx.is_empty() {
            return Err(CompactionError::NotCompactable {
                reason: "context is empty",
            });
        }
        let (started_at, cw, bpt) = (
            Instant::now(),
            u64::from(request.model.context_window.into_inner()),
            request.model.effective_bytes_per_token(),
        );
        let before_tokens = estimate_active_tokens(ctx.conversations(), &state.tracker, bpt);
        let generated = make_summary_generated(
            CompactionKind::Truncation,
            build_fallback_summary_text(ctx.conversations(), cw, bpt)?,
            request.now,
            before_tokens,
        );
        let run = |tail_retention, compaction_item| {
            let a = assemble_compacted_context(AssembleParams {
                original: ctx.conversations(),
                compaction_item,
                tail_retention,
                sampled_through_len: state.tracker.sampled_through_len,
                trigger: request.trigger,
                carryover: request.carryover,
                reconstruction_snapshot: request.reconstruction,
                reconstructor: self.reconstructor.as_ref(),
                bytes_per_token: bpt,
                now: request.now,
                tail_unseen_by_summary: false,
            });
            let est = estimate_items_tokens(&a.items, bpt);
            (a, est)
        };
        let (assembled, new_base_estimate) = match self.config.tail_retention {
            TailRetention::LastHumanOnly => run(TailRetention::LastHumanOnly, generated.item),
            TailRetention::RecentTurns { max_tokens } => {
                let first = run(
                    TailRetention::RecentTurns {
                        max_tokens: max_tokens.min((cw / 4).max(MIN_FALLBACK_SUMMARY_BYTES)),
                    },
                    generated.item.clone(),
                );
                if first.1 >= before_tokens {
                    run(TailRetention::LastHumanOnly, generated.item)
                } else {
                    first
                }
            }
        };
        Ok(commit_assembled_context(
            ctx,
            state,
            request,
            CommitParams {
                new_items: assembled.items,
                new_base_estimate,
                before_tokens,
                unsampled_tail_span: assembled.unsampled_tail_span,
                retained_tail_items: assembled.retained_tail_items,
                reconstructed_items: assembled.reconstructed_items,
                used_reconstruction_fallback: assembled.used_reconstruction_fallback,
                kind: generated.kind,
                summary: generated.summary,
                usage: Usage::default(),
                overflow_pass_after: Some(0),
                started_at,
            },
        ))
    }

    async fn generate_compaction_item(
        &self,
        ctx: &mut Context,
        request: &CompactionRequest<'_>,
        transport: &CompactionTransport<'_>,
        before_tokens: u64,
        deadline: Option<Instant>,
        total_usage: &mut Usage,
    ) -> Result<GeneratedCompaction, CompactionError> {
        if !request.require_portable_summary {
            let native = match (request.model.protocol, request.model.native_compaction) {
                (ApiProtocol::OpenAiResponses, NativeCompactionCapability::ResponsesTrigger) => {
                    match self
                        .try_native_compaction(
                            ctx,
                            request,
                            transport,
                            RequestMode::CompactTrigger,
                            true,
                            deadline,
                            total_usage,
                        )
                        .await?
                    {
                        Some(r) => Some(r),
                        None => {
                            self.try_native_compaction(
                                ctx,
                                request,
                                transport,
                                RequestMode::Compact,
                                false,
                                deadline,
                                total_usage,
                            )
                            .await?
                        }
                    }
                }
                (ApiProtocol::OpenAiResponses, NativeCompactionCapability::ResponsesEndpoint) => {
                    self.try_native_compaction(
                        ctx,
                        request,
                        transport,
                        RequestMode::Compact,
                        false,
                        deadline,
                        total_usage,
                    )
                    .await?
                }
                (ApiProtocol::AnthropicMessages, NativeCompactionCapability::AnthropicMessages) => {
                    self.try_native_compaction(
                        ctx,
                        request,
                        transport,
                        RequestMode::Compact,
                        true,
                        deadline,
                        total_usage,
                    )
                    .await?
                }
                _ => None,
            };
            if let Some(mut res) = native {
                res.usage = *total_usage;
                return Ok(res);
            }
        }
        let mut res = self
            .run_local_summary_ladder(
                ctx,
                request,
                transport,
                before_tokens,
                deadline,
                total_usage,
            )
            .await?;
        res.usage = *total_usage;
        Ok(res)
    }

    #[allow(clippy::too_many_arguments)]
    async fn try_native_compaction(
        &self,
        ctx: &Context,
        request: &CompactionRequest<'_>,
        transport: &CompactionTransport<'_>,
        mode: RequestMode<'_>,
        include_tools: bool,
        deadline: Option<Instant>,
        total_usage: &mut Usage,
    ) -> Result<Option<GeneratedCompaction>, CompactionError> {
        let tools_cfg = include_tools
            .then(|| {
                request
                    .tools
                    .filter(|t| t.defs.tool_len() > 0)
                    .map(|t| ToolsConfig::from_custom(t.defs))
            })
            .flatten();
        let body = self.serialize_compaction_body(
            ctx,
            request,
            request.model.max_output_tokens,
            tools_cfg,
            mode,
            false,
        )?;
        let resp = match self
            .send_serialized_call(body, request, transport, mode, deadline, total_usage)
            .await
        {
            Ok(r) => r,
            Err(CompactionError::Model(e))
                if matches!(
                    e.kind,
                    ModelErrorKind::BadRequest | ModelErrorKind::ModelNotFound
                ) =>
            {
                return Ok(None);
            }
            Err(e) => return Err(e),
        };
        let origin = CompactionOrigin::new(
            request.model.protocol,
            request.model.endpoint_url.clone(),
            request.model.model_id.clone(),
        );
        let pre = to_optional_token_count(estimate_items_tokens(
            ctx.conversations(),
            request.model.effective_bytes_per_token(),
        ));

        if request.model.protocol == ApiProtocol::AnthropicMessages {
            let Some(block) = resp
                .items
                .iter()
                .filter_map(|i| match i {
                    ConversationItem::Assistant(a) => a.messages_content.as_deref(),
                    _ => None,
                })
                .flatten()
                .filter_map(|b| match b {
                    MessagesContentBlock::Compaction(c) => Some(c),
                    _ => None,
                })
                .next_back()
                .cloned()
            else {
                return Ok(None);
            };
            let summary_opt = block.content.as_deref().and_then(|t| {
                match CompactionSummaryText::try_new(Arc::<str>::from(neutralize_boundary_tags(t).as_ref())) {
                    Ok(s) => Some(s),
                    Err(err) => { tracing::warn!(error = %err, "anthropic native compaction block returned invalid summary text"); None }
                }
            });
            let native = NativeCompaction::anthropic(origin, block);
            let item = match summary_opt.clone() {
                Some(s) => CompactionItem::native_with_summary(native, s, Some(request.now), pre),
                None => CompactionItem::native(native, Some(request.now), pre),
            };
            return Ok(Some(GeneratedCompaction {
                kind: CompactionKind::NativeAnthropic,
                item,
                summary: summary_opt,
                usage: Usage::default(),
            }));
        }

        let compact_items: Vec<CompactItem> = resp
            .items
            .iter()
            .filter_map(|i| match i {
                ConversationItem::ResponsesOutput(h) => Some(h.output.iter()),
                _ => None,
            })
            .flatten()
            .filter_map(|o| match o {
                OutputItem::Compaction(c) => Some(CompactItem::Compaction {
                    id: c.id.clone(),
                    encrypted_content: c.encrypted_content.clone(),
                }),
                _ => None,
            })
            .collect();
        if compact_items.is_empty() {
            return Ok(None);
        }
        Ok(Some(GeneratedCompaction {
            kind: CompactionKind::NativeResponses,
            item: CompactionItem::native(
                NativeCompaction::responses(origin, compact_items),
                Some(request.now),
                pre,
            ),
            summary: None,
            usage: Usage::default(),
        }))
    }

    async fn run_local_summary_ladder(
        &self,
        ctx: &mut Context,
        request: &CompactionRequest<'_>,
        transport: &CompactionTransport<'_>,
        before_tokens: u64,
        deadline: Option<Instant>,
        total_usage: &mut Usage,
    ) -> Result<GeneratedCompaction, CompactionError> {
        let (cw, bpt) = (
            u64::from(request.model.context_window.into_inner()),
            request.model.effective_bytes_per_token(),
        );
        let model_max_out = u64::from(request.model.max_output_tokens.into_inner());
        let roi_cap = if self.reasoning == Some(ReasoningConfig::Disabled) {
            (before_tokens / 4).max(MIN_SUMMARY_ROI_RESERVE_TOKENS)
        } else {
            self.config.summary_reserve_tokens
        };
        let desired_reserve = self
            .config
            .summary_reserve_tokens
            .min(cw / 2)
            .min(roi_cap)
            .max(1);
        let summary_reserve = model_max_out
            .max(MIN_REASONING_SUMMARY_RESERVE_TOKENS)
            .min(desired_reserve);
        let fitted_budget = cw
            .saturating_sub(summary_reserve)
            .saturating_sub(request.system_prompt.map_or(0, |s| s.estimated_tokens(bpt)))
            .saturating_sub(request.tools.map_or(0, |t| t.estimated_tokens(bpt)))
            .max(1_024);
        let lossy_budget = (cw.saturating_mul(7) / 10).max(1_024);
        let has_prior_summary = ctx
            .conversations()
            .iter()
            .any(ConversationItem::is_compaction);
        let has_reconstruction = request.reconstruction.is_some_and(|s| !s.is_empty());
        let already_omitted = has_omitted_tool_placeholder(ctx.conversations());
        let stages: &[LadderStage] = if before_tokens > fitted_budget {
            &[LadderStage::VerbatimFitted, LadderStage::Lossy]
        } else {
            &[
                LadderStage::Verbatim,
                LadderStage::VerbatimFitted,
                LadderStage::Lossy,
            ]
        };
        let active_tools = request
            .tools
            .filter(|t| t.defs.tool_len() > 0)
            .map(|t| t.defs);
        let mut fallback_eligible = false;
        let mut skip_fitted = false;

        for &stage in stages {
            if stage == LadderStage::VerbatimFitted && skip_fitted {
                continue;
            }
            if request.cancel.is_cancelled() {
                return Err(CompactionError::Cancelled);
            }
            let stage_has_tools = active_tools.is_some()
                && !matches!(
                    stage,
                    LadderStage::Lossy | LadderStage::DeterministicTruncation
                );
            let prompt = build_v1_summary_prompt(V1SummaryPromptOptions {
                has_tools: stage_has_tools,
                has_prior_summary,
                has_reconstruction,
                has_omitted_content: already_omitted || stage != LadderStage::Verbatim,
                custom_instructions: request.custom_instructions,
            });
            let tools_cfg = stage_has_tools
                .then_some(active_tools)
                .flatten()
                .map(ToolsConfig::from_custom);
            let owned_input = if stage == LadderStage::Verbatim
                && can_serialize_verbatim_in_place(ctx.conversations(), request.model.protocol)
            {
                None
            } else {
                Some(match stage {
                    LadderStage::Verbatim => prepare_verbatim_input(
                        ctx.conversations(),
                        request.model.protocol,
                        &prompt,
                        request.now,
                    ),
                    LadderStage::VerbatimFitted => prepare_fitted_input(
                        ctx.conversations(),
                        request.model.protocol,
                        fitted_budget,
                        bpt,
                        &prompt,
                        request.now,
                    ),
                    LadderStage::Lossy | LadderStage::DeterministicTruncation => {
                        prepare_lossy_input(
                            ctx.conversations(),
                            lossy_budget,
                            bpt,
                            &prompt,
                            request.now,
                        )
                    }
                })
            };

            let mut cur_reserve = summary_reserve;
            match self
                .sample_stage_summary(
                    ctx,
                    owned_input.as_ref(),
                    &prompt,
                    tools_cfg,
                    request,
                    transport,
                    &mut cur_reserve,
                    desired_reserve,
                    model_max_out,
                    deadline,
                    total_usage,
                )
                .await
            {
                Ok(summary_text) => {
                    return Ok(make_summary_generated(
                        CompactionKind::Summary,
                        summary_text,
                        request.now,
                        before_tokens,
                    ));
                }
                Err(CompactionError::Model(e))
                    if classify_model_error(&e) == CompactionFailureClass::SizeOrSchema =>
                {
                    fallback_eligible = true;
                }
                Err(CompactionError::InvalidSummary { reason }) => {
                    fallback_eligible = true;
                    if !stage_has_tools || reason.contains("output budget") {
                        break;
                    }
                    if stage == LadderStage::Verbatim && before_tokens <= fitted_budget {
                        skip_fitted = true;
                    }
                }
                Err(e) => return Err(e),
            }
        }

        if fallback_eligible {
            let summary_text = build_fallback_summary_text(ctx.conversations(), cw, bpt)?;
            return Ok(make_summary_generated(
                CompactionKind::Truncation,
                summary_text,
                request.now,
                before_tokens,
            ));
        }
        Err(CompactionError::NotCompactable {
            reason: "all compaction stages exhausted",
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn sample_stage_summary(
        &self,
        ctx: &mut Context,
        owned_input: Option<&Context>,
        prompt: &str,
        tools_cfg: Option<ToolsConfig<'_>>,
        request: &CompactionRequest<'_>,
        transport: &CompactionTransport<'_>,
        cur_reserve: &mut u64,
        desired_reserve: u64,
        model_max_out: u64,
        deadline: Option<Instant>,
        total_usage: &mut Usage,
    ) -> Result<CompactionSummaryText, CompactionError> {
        let (
            max_attempts,
            mut attempt,
            mut disable_reasoning,
            mut disable_rejected,
            mut max_reserve,
        ) = (
            self.config.max_summary_attempts.max(1),
            1_u32,
            self.reasoning.is_none(),
            false,
            desired_reserve,
        );
        loop {
            if request.cancel.is_cancelled() {
                return Err(CompactionError::Cancelled);
            }
            if deadline.is_some_and(|dl| Instant::now() >= dl) {
                return Err(simple_model_err(
                    ModelErrorKind::Timeout,
                    "compaction wall-clock budget exceeded",
                ));
            }
            let max_out = resolve_summary_max_output(*cur_reserve, request.model.max_output_tokens);
            let body = if let Some(input_ctx) = owned_input {
                self.serialize_compaction_body(
                    input_ctx,
                    request,
                    max_out,
                    tools_cfg,
                    RequestMode::Standard,
                    disable_reasoning,
                )?
            } else {
                ctx.push(make_summary_prompt_item(prompt, request.now));
                let res = self.serialize_compaction_body(
                    ctx,
                    request,
                    max_out,
                    tools_cfg,
                    RequestMode::Standard,
                    disable_reasoning,
                );
                let _popped = ctx.pop();
                res?
            };
            let resp = match self
                .send_serialized_call(
                    body,
                    request,
                    transport,
                    RequestMode::Standard,
                    deadline,
                    total_usage,
                )
                .await
            {
                Ok(r) => r,
                Err(CompactionError::Model(err))
                    if err.kind == ModelErrorKind::BadRequest && disable_reasoning =>
                {
                    (disable_reasoning, disable_rejected) = (false, true);
                    continue;
                }
                Err(CompactionError::Model(err))
                    if err.kind == ModelErrorKind::BadRequest && *cur_reserve > model_max_out =>
                {
                    (*cur_reserve, max_reserve) = (model_max_out, model_max_out);
                    continue;
                }
                Err(CompactionError::Model(err)) => match classify_model_error(&err) {
                    CompactionFailureClass::Transient | CompactionFailureClass::RateLimit
                        if attempt < max_attempts =>
                    {
                        let ms = err
                            .retry_after_ms
                            .map_or(RETRY_DELAY_SECS.saturating_mul(1_000), |d| d.into_inner());
                        sleep_before_retry(Duration::from_millis(ms), deadline, &request.cancel)
                            .await?;
                        attempt = attempt.saturating_add(1);
                        continue;
                    }
                    _ => return Err(CompactionError::Model(err)),
                },
                Err(err) => return Err(err),
            };
            match clean_compaction_summary(&resp.text_content(), self.config.min_summary_chars) {
                Ok(cleaned) => {
                    return CompactionSummaryText::try_new(Arc::<str>::from(cleaned.text)).map_err(
                        |err| {
                            tracing::warn!(error = %err, "cleaned compaction summary rejected");
                            CompactionError::InvalidSummary {
                                reason: "cleaned summary is blank",
                            }
                        },
                    );
                }
                Err(_err) if attempt < max_attempts => {
                    if resp.stop_reason == Some(StopReason::MaxTokens)
                        || resp.usage.is_some_and(|u| u.reasoning_tokens > 0)
                    {
                        let mut adjusted = false;
                        if !disable_reasoning
                            && !disable_rejected
                            && self.reasoning != Some(ReasoningConfig::Disabled)
                        {
                            (disable_reasoning, adjusted) = (true, true);
                        }
                        if *cur_reserve < max_reserve {
                            (*cur_reserve, adjusted) =
                                (cur_reserve.saturating_mul(2).min(max_reserve), true);
                        }
                        if !adjusted {
                            return Err(CompactionError::InvalidSummary {
                                reason: "compaction summary exhausted output budget during reasoning",
                            });
                        }
                        attempt = attempt.saturating_add(1);
                        continue;
                    }
                    sleep_before_retry(
                        Duration::from_secs(RETRY_DELAY_SECS),
                        deadline,
                        &request.cancel,
                    )
                    .await?;
                    attempt = attempt.saturating_add(1);
                }
                Err(err) => {
                    return Err(if resp.stop_reason == Some(StopReason::MaxTokens) {
                        CompactionError::InvalidSummary {
                            reason: "compaction summary exhausted output budget",
                        }
                    } else {
                        err
                    });
                }
            }
        }
    }

    fn serialize_compaction_body(
        &self,
        input_ctx: &Context,
        request: &CompactionRequest<'_>,
        max_out: MaxOutputTokens,
        tools_cfg: Option<ToolsConfig<'_>>,
        mode: RequestMode<'_>,
        force_disable_reasoning: bool,
    ) -> Result<Bytes, CompactionError> {
        let mut inf = InferenceConfig::new(&request.model.model_id, max_out)
            .with_stream(self.stream)
            .with_endpoint_url(&request.model.endpoint_url);
        if matches!(mode, RequestMode::Standard)
            && let Some(r) = if force_disable_reasoning {
                Some(ReasoningConfig::Disabled)
            } else {
                self.reasoning
            }
        {
            inf = inf.with_reasoning(r);
        }
        if let Some(sys) = request.system_prompt {
            inf = inf.with_system(sys.prompt);
        }
        if let Some(tools) = tools_cfg {
            inf = inf.with_tools(tools);
        }
        let ser_req = SerializationRequest::new(input_ctx, &inf).with_mode(mode);
        serialize_request_bytes(request.model.protocol, &ser_req).map_err(|err| {
            simple_model_err(
                ModelErrorKind::BadRequest,
                format!("failed to serialize compaction request: {err}"),
            )
        })
    }

    async fn send_serialized_call(
        &self,
        body: Bytes,
        request: &CompactionRequest<'_>,
        transport: &CompactionTransport<'_>,
        mode: RequestMode<'_>,
        deadline: Option<Instant>,
        total_usage: &mut Usage,
    ) -> Result<CompletedResponse, CompactionError> {
        let (default_path, mut headers) = route_for_protocol(request.model.protocol, mode);
        let path = match transport.request_path {
            Some(c)
                if request.model.protocol == ApiProtocol::OpenAiResponses
                    && matches!(mode, RequestMode::Compact)
                    && !c.ends_with("/compact") =>
            {
                format!("{}/compact", c.trim_end_matches('/'))
            }
            Some(c) => c.to_owned(),
            None => default_path.to_owned(),
        };
        headers.extend(self.extra_headers.iter().cloned());
        headers.extend(
            transport
                .extra_headers
                .iter()
                .map(|(k, v)| (k.as_ref().to_owned(), v.as_ref().to_owned())),
        );
        let (tx, mut rx) = mpsc::channel(256);
        let mut options = transport
            .sampler_options
            .cloned()
            .unwrap_or_else(|| RequestOptions {
                timeouts: TimeoutConfig {
                    connect_timeout: Duration::from_secs(10),
                    idle_timeout: DEFAULT_COMPACTION_IDLE_TIMEOUT,
                },
                ..RequestOptions::default()
            });
        if let Some(dl) = deadline {
            options.timeouts.idle_timeout = options.timeouts.idle_timeout.min(
                dl.saturating_duration_since(Instant::now())
                    .max(Duration::from_secs(1)),
            );
        }
        options.response_mode = if self.stream {
            ResponseMode::SseStream
        } else {
            ResponseMode::UnaryBytes
        };
        options.decode = ResponseDecode::Protocol(ProtocolDecodeContext {
            protocol: request.model.protocol,
            model_id: request.model.model_id.clone(),
            reasoning_effort: ReasoningEffort::None,
        });
        options.cancel_token = Some(request.cancel.clone());
        options.emit_raw_frames = false;
        let sampler_req = SamplerRequest::with_options(
            RequestId::now_v7(),
            Arc::clone(request.endpoint),
            HttpRequestSpec {
                path,
                headers,
                body,
            },
            tx,
            options,
        );
        self.sampler
            .submit(sampler_req)
            .await
            .map_err(transport_error_to_compaction_error)?;

        let wait_dur = deadline.map_or(DEFAULT_COMPACTION_WAIT_TIMEOUT, |dl| {
            dl.saturating_duration_since(Instant::now())
        });
        let mut partial_usage: Option<Usage> = None;
        let res = match timeout(wait_dur, async {
            loop {
                tokio::select! {
                    biased;
                    () = request.cancel.cancelled() => return Err(CompactionError::Cancelled),
                    ev = rx.recv() => match ev {
                        Some(SamplerEvent::UsageReported { usage, .. }) => partial_usage = Some(usage),
                        Some(SamplerEvent::Completed { response, .. }) => { partial_usage = response.usage.or(partial_usage); return Ok(*response); }
                        Some(SamplerEvent::Failed { error, received_usage, .. }) => { partial_usage = received_usage.or(partial_usage); return Err(transport_error_to_compaction_error(*error)); }
                        Some(_) => {}
                        None => return Err(simple_model_err(ModelErrorKind::StreamIncomplete, "sampler channel closed without terminal event")),
                    }
                }
            }
        })
        .await
        {
            Ok(inner) => inner,
            Err(_elapsed) => Err(simple_model_err(
                ModelErrorKind::Timeout,
                "compaction request timed out",
            )),
        };
        if let Some(u) = partial_usage {
            *total_usage += u;
        }
        res
    }
}

impl CompactionStrategy for V1CompactionStrategy {
    fn descriptor(&self) -> StrategyDescriptor {
        StrategyDescriptor {
            name: "aelita-v1",
            version: VERSION,
            supported_kinds: V1_SUPPORTED_KINDS,
        }
    }
    fn evaluate(
        &self,
        ctx: &Context,
        state: &CompactionState,
        model: &ModelWindowSpec,
    ) -> WindowStatus {
        let active = estimate_active_tokens(
            ctx.conversations(),
            &state.tracker,
            model.effective_bytes_per_token(),
        );
        evaluate_window_status(
            active,
            state.tracker.prefill_tokens,
            self.config.threshold_scope,
            model,
            self.config.auto_compact_window,
            self.config.window_thresholds(),
        )
    }
    fn project_for_request<'a>(
        &self,
        ctx: &'a Context,
        state: &CompactionState,
        model: &ModelWindowSpec,
    ) -> ProjectedContext<'a> {
        project_context_for_request(
            ctx,
            state,
            model,
            self.config.pruning,
            self.config.image_budget,
        )
    }
    fn compact<'a>(
        &'a self,
        ctx: &'a mut Context,
        state: &'a mut CompactionState,
        request: CompactionRequest<'a>,
    ) -> BoxFuture<'a, Result<CompactionOutcome, CompactionError>> {
        Box::pin(async move {
            self.execute_compact(
                ctx,
                state,
                request,
                &CompactionTransport::default(),
                &mut Usage::default(),
            )
            .await
        })
    }
    fn compact_with_options<'a>(
        &'a self,
        ctx: &'a mut Context,
        state: &'a mut CompactionState,
        request: CompactionRequest<'a>,
        transport: &'a CompactionTransport<'a>,
        usage_out: &'a mut Usage,
    ) -> BoxFuture<'a, Result<CompactionOutcome, CompactionError>> {
        Box::pin(self.execute_compact(ctx, state, request, transport, usage_out))
    }
    fn deterministic_truncate(
        &self,
        ctx: &mut Context,
        state: &mut CompactionState,
        request: &CompactionRequest<'_>,
    ) -> Result<CompactionOutcome, CompactionError> {
        self.deterministic_truncate_in_place(ctx, state, request)
    }
    fn evaluate_model_switch(
        &self,
        ctx: &Context,
        state: &CompactionState,
        prev: &ModelWindowSpec,
        next: &ModelWindowSpec,
    ) -> ModelSwitchAction {
        Self::evaluate_model_switch(self, ctx, state, prev, next)
    }
    fn try_start_prefire(
        &self,
        ctx: &Context,
        state: &CompactionState,
        request: PrefireRequest<'_>,
    ) -> Result<Option<PrefireSlot>, CompactionError> {
        Self::try_start_prefire(self, ctx, state, request)
    }
    fn try_start_prefire_with_transport(
        &self,
        ctx: &Context,
        state: &CompactionState,
        request: PrefireRequest<'_>,
        transport: OwnedCompactionTransport,
    ) -> Result<Option<PrefireSlot>, CompactionError> {
        Self::try_start_prefire_with_transport(self, ctx, state, request, transport)
    }
    fn try_install_prefire<'a>(
        &'a self,
        ctx: &'a mut Context,
        state: &'a mut CompactionState,
        slot: PrefireSlot,
        request: &'a CompactionRequest<'a>,
    ) -> BoxFuture<'a, Option<CompactionOutcome>> {
        Box::pin(Self::try_install_prefire(self, ctx, state, slot, request))
    }
}

fn commit_assembled_context(
    ctx: &mut Context,
    state: &mut CompactionState,
    request: &CompactionRequest<'_>,
    p: CommitParams,
) -> CompactionOutcome {
    let mut replaced_items = Vec::with_capacity(ctx.len());
    while let Some(item) = ctx.pop() {
        replaced_items.push(item);
    }
    replaced_items.reverse();
    ctx.extend(p.new_items);

    state.record_compaction_committed(
        ctx.len(),
        p.unsampled_tail_span,
        p.new_base_estimate,
        p.before_tokens,
        request.now,
        request.model.compaction_hash.as_ref().map(Arc::clone),
    );
    if let Some(pass) = p.overflow_pass_after {
        state.overflow_pass = pass;
    }
    if request.trigger == CompactionTrigger::Manual {
        state.rapid_refill.reset();
    } else if is_auto_trigger(request.trigger) {
        state.rapid_refill.record_compaction_committed();
    }

    let after_tokens = state
        .tracker
        .anchor
        .map_or(p.new_base_estimate, |a| a.reported_tokens);
    CompactionOutcome {
        version: VERSION,
        kind: p.kind,
        before_tokens: p.before_tokens,
        after_tokens,
        usage: p.usage,
        replaced_items,
        retained_tail_items: p.retained_tail_items,
        reconstructed_items: p.reconstructed_items,
        used_reconstruction_fallback: p.used_reconstruction_fallback,
        duration_ms: DurationMs::from(p.started_at.elapsed()),
        summary: p.summary,
    }
}

#[inline]
const fn is_auto_trigger(t: CompactionTrigger) -> bool {
    matches!(
        t,
        CompactionTrigger::ThresholdReached | CompactionTrigger::ContextOverflow
    )
}

#[inline]
fn make_summary_generated(
    kind: CompactionKind,
    summary: CompactionSummaryText,
    now: Timestamp,
    before_tokens: u64,
) -> GeneratedCompaction {
    GeneratedCompaction {
        kind,
        item: CompactionItem::summary(
            summary.clone(),
            Some(now),
            to_optional_token_count(before_tokens),
        ),
        summary: Some(summary),
        usage: Usage::default(),
    }
}

fn resolve_summary_max_output(summary_reserve: u64, fallback: MaxOutputTokens) -> MaxOutputTokens {
    match u32::try_from(summary_reserve.max(1)).map(MaxOutputTokens::try_new) {
        Ok(Ok(v)) => v,
        Ok(Err(err)) => {
            tracing::warn!(summary_reserve, error = %err, "summary_reserve_tokens rejected");
            fallback
        }
        Err(err) => {
            tracing::warn!(summary_reserve, error = %err, "summary_reserve_tokens exceeds u32");
            fallback
        }
    }
}

fn route_for_protocol(
    protocol: ApiProtocol,
    mode: RequestMode<'_>,
) -> (&'static str, Vec<(String, String)>) {
    match protocol {
        ApiProtocol::OpenAiChatCompletions => ("/v1/chat/completions", Vec::new()),
        ApiProtocol::OpenAiResponses => (
            if matches!(mode, RequestMode::Compact) {
                "/v1/responses/compact"
            } else {
                "/v1/responses"
            },
            Vec::new(),
        ),
        ApiProtocol::AnthropicMessages => (
            "/v1/messages",
            vec![(
                ANTHROPIC_VERSION_HEADER.0.to_owned(),
                ANTHROPIC_VERSION_HEADER.1.to_owned(),
            )],
        ),
    }
}

fn record_guard_failure(guard: &mut CompactionGuard, err: &CompactionError) {
    match err {
        CompactionError::Model(m) => guard.record_failure(classify_model_error(m)),
        CompactionError::InvalidSummary { .. } => {
            guard.record_failure(CompactionFailureClass::Transient)
        }
        CompactionError::NotCompactable { .. }
        | CompactionError::OverflowConvergenceFailed { .. }
        | CompactionError::IncompatibleNativeState { .. } => {
            guard.record_failure(CompactionFailureClass::SizeOrSchema)
        }
        CompactionError::Suppressed { .. }
        | CompactionError::RapidRefillThrashing { .. }
        | CompactionError::Cancelled
        | CompactionError::InvalidConfig { .. } => {}
    }
}

async fn sleep_before_retry(
    delay: Duration,
    deadline: Option<Instant>,
    cancel: &CancellationToken,
) -> Result<(), CompactionError> {
    if cancel.is_cancelled() {
        return Err(CompactionError::Cancelled);
    }
    let wait = match deadline {
        Some(dl) => {
            let rem = dl.saturating_duration_since(Instant::now());
            if delay >= rem {
                return Err(simple_model_err(
                    ModelErrorKind::Timeout,
                    "compaction wall-clock budget exceeded",
                ));
            }
            delay.min(rem)
        }
        None => delay,
    };
    tokio::select! { () = cancel.cancelled() => Err(CompactionError::Cancelled), () = sleep(wait) => Ok(()) }
}

fn to_optional_token_count(tokens: u64) -> Option<TokenCount> {
    match u32::try_from(tokens) {
        Ok(v) => Some(TokenCount::new(v)),
        Err(err) => {
            tracing::warn!(tokens, error = %err, "pre_compaction_tokens exceeds u32");
            None
        }
    }
}

#[inline]
fn simple_model_err(kind: ModelErrorKind, message: impl Into<String>) -> CompactionError {
    CompactionError::Model(ModelError {
        kind,
        http_status: None,
        provider_code: None,
        retry_after_ms: None,
        message: message.into(),
    })
}

fn transport_error_to_compaction_error(err: TransportError) -> CompactionError {
    match err {
        TransportError::Cancelled => CompactionError::Cancelled,
        TransportError::RequestTooLarge {
            actual_bytes,
            max_bytes,
        } => CompactionError::Model(ModelError {
            kind: ModelErrorKind::ContextOverflow,
            http_status: None,
            provider_code: Some("request_too_large".to_owned()),
            retry_after_ms: None,
            message: format!("request body {actual_bytes} bytes exceeds limit {max_bytes} bytes"),
        }),
        TransportError::HttpStatus {
            status,
            body,
            retry_after_secs,
            error_code,
            ..
        } => {
            let msg = String::from_utf8_lossy(&body).into_owned();
            let kind = match status.into_inner() {
                401 => ModelErrorKind::Authentication,
                402 => ModelErrorKind::BillingOrQuota,
                403 => ModelErrorKind::PermissionDenied,
                404 => {
                    if is_route_not_found_404(error_code.as_deref(), &msg) {
                        ModelErrorKind::BadRequest
                    } else {
                        ModelErrorKind::ModelNotFound
                    }
                }
                413 => ModelErrorKind::ContextOverflow,
                429 => ModelErrorKind::RateLimited,
                503 | 529 => ModelErrorKind::Overloaded,
                500..=599 => ModelErrorKind::ServerError,
                _ => classify_provider_error(
                    error_code.as_deref(),
                    &msg,
                    None,
                    ModelErrorKind::BadRequest,
                ),
            };
            CompactionError::Model(ModelError {
                kind,
                http_status: Some(status),
                provider_code: error_code.map(|c| c.as_str().to_owned()),
                retry_after_ms: retry_after_secs.map(|s| DurationMs::new(s.saturating_mul(1_000))),
                message: msg,
            })
        }
        TransportError::StreamError {
            error_type,
            message,
            code,
            ..
        } => {
            let over = match error_type.as_str() {
                "rate_limit_error" => Some(ModelErrorKind::RateLimited),
                "overloaded_error" => Some(ModelErrorKind::Overloaded),
                _ => None,
            };
            CompactionError::Model(ModelError {
                kind: classify_provider_error(
                    code.as_ref(),
                    &message,
                    over,
                    ModelErrorKind::ServerError,
                ),
                http_status: None,
                provider_code: code.map(|c| c.as_str().to_owned()),
                retry_after_ms: None,
                message,
            })
        }
        TransportError::ConnectTimeout { .. } | TransportError::IdleTimeout { .. } => {
            simple_model_err(ModelErrorKind::Timeout, err.to_string())
        }
        TransportError::Connect { .. } => {
            simple_model_err(ModelErrorKind::Network, err.to_string())
        }
        TransportError::StreamBroken { .. }
        | TransportError::IncompleteStream { .. }
        | TransportError::MaxTokensTruncation => {
            simple_model_err(ModelErrorKind::StreamIncomplete, err.to_string())
        }
        TransportError::ProtocolDecode { .. } | TransportError::BufferOverflow { .. } => {
            simple_model_err(ModelErrorKind::ProtocolDecode, err.to_string())
        }
        TransportError::Credential(_) => {
            simple_model_err(ModelErrorKind::Authentication, err.to_string())
        }
        TransportError::InvalidRequest { .. } => {
            simple_model_err(ModelErrorKind::BadRequest, err.to_string())
        }
        TransportError::DoomLoopAborted { .. }
        | TransportError::QueueFull { .. }
        | TransportError::EvictedFromQueue
        | TransportError::ActorClosed => {
            simple_model_err(ModelErrorKind::ServerError, err.to_string())
        }
    }
}

fn has_omitted_tool_placeholder(items: &[ConversationItem]) -> bool {
    items.iter().any(|item| matches!(item, ConversationItem::ToolResult(tr) if tr.content.iter().any(|p| {
        matches!(p, ToolExecOutput::Text(t) if t.as_str().contains(HARD_CLEAR_TOOL_PLACEHOLDER) || t.as_str().contains(SOFT_TRIM_SEPARATOR))
    })))
}

fn classify_provider_error(
    code: Option<&ApiErrorCode>,
    text: &str,
    override_kind: Option<ModelErrorKind>,
    fallback: ModelErrorKind,
) -> ModelErrorKind {
    match code {
        Some(ApiErrorCode::InvalidImage) => ModelErrorKind::ImageRejected,
        Some(ApiErrorCode::ContextOverflow(_)) => ModelErrorKind::ContextOverflow,
        _ => override_kind.unwrap_or_else(|| {
            if looks_like_context_overflow(text) {
                ModelErrorKind::ContextOverflow
            } else {
                fallback
            }
        }),
    }
}
fn looks_like_context_overflow(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "prompt is too long",
        "context_length_exceeded",
        "maximum context length",
        "too many tokens",
        "input is too long",
    ]
    .iter()
    .any(|n| lower.contains(n))
}

fn build_fallback_summary_text(
    items: &[ConversationItem],
    cw: u64,
    bpt: u64,
) -> Result<CompactionSummaryText, CompactionError> {
    let min_b = (DEFAULT_DETERMINISTIC_FALLBACK_MIN_BYTES as u64)
        .min((cw / 4).saturating_mul(bpt).max(MIN_FALLBACK_SUMMARY_BYTES));
    let max_bytes = (cw.saturating_mul(2) / 100)
        .saturating_mul(bpt)
        .clamp(min_b, DEFAULT_DETERMINISTIC_FALLBACK_MAX_BYTES as u64) as usize;
    CompactionSummaryText::try_new(Arc::<str>::from(build_deterministic_fallback_summary(
        items, max_bytes,
    )))
    .map_err(|err| {
        tracing::warn!(error = %err, "deterministic fallback summary rejected");
        CompactionError::InvalidSummary {
            reason: "deterministic fallback summary is empty",
        }
    })
}

fn contains_ascii_ci(haystack: &str, needle: &str) -> bool {
    let (h, n) = (haystack.as_bytes(), needle.as_bytes());
    n.is_empty() || h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
}

fn is_route_not_found_404(code: Option<&ApiErrorCode>, body: &str) -> bool {
    const PATS: &[&str] = &[
        "invalid url",
        "cannot post",
        "cannot get",
        "page not found",
        "route not found",
        "endpoint not found",
        "unknown endpoint",
        "unknown path",
        "no route",
        "<html>",
        "<!doctype html",
    ];
    !code.is_some_and(|c| c.as_str().eq_ignore_ascii_case("model_not_found"))
        && !contains_ascii_ci(body, "model")
        && PATS.iter().any(|p| contains_ascii_ci(body, p))
}
