//! V1 负责调度、校验候选结果与提交。采样、重建和缓存都不持有会话所有权。

use std::borrow::Cow;
use std::time::{Duration, Instant};

use aelita_sampler::{CanonicalErrorKind, SamplerMailAddr};
use aelita_types::context::{Context, ConversationItem};
use aelita_types::id::DurationMs;
use aelita_types::protocol::{ApiProtocol, Usage};
use futures::future::BoxFuture;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::error::{CompactionError, IncompatibleNativeState, OverflowConvergence};
use crate::strategy::CompactionStrategy;
use crate::types::{
    CompactionKind, CompactionOutcome, CompactionRequest, CompactionState, CompactionTrigger,
    ModelSwitchAction, ModelWindowSpec, NativeCompactionCapability, PrefireRequest,
    ProjectedContext, WindowLevel, WindowStatus,
};
use crate::util::fingerprint::fingerprint_items;
use crate::util::projection::{project_context_for_request, project_context_for_request_cached};
use crate::util::token::{
    estimate_active_tokens_cached, estimate_items_tokens, evaluate_window_status,
};
use crate::version::StrategyDescriptor;

use super::VERSION;
use super::assemble::{
    AssembleParams, assemble_compacted_context, is_retained_leading_prefix, summary_end,
};
use super::config::{RecentTurns, TailRetention, V1Config};
use super::generate::{deterministic, generate};
use super::prefire::{
    GeneratedCompaction, PrefireMeta, PrefireResult, PrefireSlot, evaluate_model_switch,
    find_incompatible_native_protocol, select_prefire_prefix_len,
};
use super::sample::Sampling;

pub const V1_SUPPORTED_KINDS: &[CompactionKind] = &[
    CompactionKind::Summary,
    CompactionKind::NativeResponses,
    CompactionKind::NativeAnthropic,
    CompactionKind::Truncation,
];

pub struct V1CompactionStrategy {
    config: V1Config,
    sampler: SamplerMailAddr,
}

/// 所有可能失败的检查在替换会话之前完成。后台候选还需要验证实时后缀的水位。
struct Candidate {
    generated: GeneratedCompaction,
    prefire_prefix: Option<usize>,
    usage: Usage,
    started: Instant,
}

impl V1CompactionStrategy {
    pub fn new(config: V1Config, sampler: SamplerMailAddr) -> Result<Self, CompactionError> {
        config.validate()?;
        Ok(Self { config, sampler })
    }

    fn prepare(
        &self,
        ctx: &Context,
        state: &CompactionState,
        request: &CompactionRequest<'_>,
    ) -> Result<usize, CompactionError> {
        if request.cancel.is_cancelled() {
            return Err(CompactionError::Cancelled);
        }
        validate_model(request.model, &request.endpoint.base_url)?;
        match find_incompatible_native_protocol(ctx, request.model) {
            Some(actual_protocol) => {
                return Err(IncompatibleNativeState {
                    expected_protocol: request.model.protocol,
                    actual_protocol,
                }
                .into());
            }
            None => { /* 原生检查点可在当前端点回放。 */ }
        }
        let end = summary_end(ctx.conversations(), state.tracker.sampled_through_len);
        if ctx
            .conversations()
            .split_at(end)
            .0
            .iter()
            .all(is_retained_leading_prefix)
        {
            return Err(CompactionError::NotCompactable("没有可替换的历史"));
        }
        if request.trigger == CompactionTrigger::ContextOverflow
            && state.overflow_pass >= self.config.max_overflow_passes
        {
            let before = self.evaluate(ctx, state, request.model).active_tokens;
            return Err(OverflowConvergence {
                pass: state.overflow_pass.saturating_add(1),
                before_tokens: before,
                after_tokens: before,
            }
            .into());
        }
        Ok(end)
    }

    fn commit(
        &self,
        ctx: &mut Context,
        state: &mut CompactionState,
        request: &CompactionRequest<'_>,
        candidate: Candidate,
    ) -> Result<Option<CompactionOutcome>, CompactionError> {
        let Candidate {
            generated,
            prefire_prefix,
            usage,
            started,
        } = candidate;
        let model = request.model;
        let status = self.evaluate(ctx, state, model);
        let before = status.active_tokens;
        let bpt = model.effective_bytes_per_token();
        let tail_retention = match self.config.tail_retention {
            TailRetention::RecentTurns(limit) => TailRetention::RecentTurns(RecentTurns {
                max_tokens: limit.max_tokens.min(status.effective_window / 4),
            }),
            TailRetention::LastHumanOnly => TailRetention::LastHumanOnly,
        };
        let summary = generated.item.summary.clone();
        let assemble = |compaction_item, policy| {
            assemble_compacted_context(AssembleParams {
                original: ctx.conversations(),
                sampled_through_len: state.tracker.sampled_through_len,
                prefire_prefix,
                compaction_item,
                tail_retention: policy,
                request,
                reconstruction: self.config.reconstruction,
                available_tokens: status
                    .hard_effective_window
                    .saturating_sub(request.fixed_input_tokens(true)),
            })
        };
        let mut assembled = assemble(generated.item, tail_retention);
        let mut estimate = estimate_items_tokens(&assembled.items, bpt);
        if prefire_prefix.is_none()
            && tail_retention != TailRetention::LastHumanOnly
            && (assembled.missing_critical_state || estimate >= before)
        {
            // 保尾与摘要重复或挤占关键态时，复用检查点，缩到最后一条真实提问。
            let checkpoint = assembled
                .items
                .into_iter()
                .find_map(|item| {
                    let ConversationItem::Compaction(checkpoint) = item else {
                        return None;
                    };
                    Some(checkpoint)
                })
                .ok_or(CompactionError::NotCompactable("重组结果缺少压缩检查点"))?;
            assembled = assemble(checkpoint, TailRetention::LastHumanOnly);
            estimate = estimate_items_tokens(&assembled.items, bpt);
        }
        if assembled.missing_critical_state {
            if prefire_prefix.is_some() {
                return Ok(None);
            }
            return Err(CompactionError::NotCompactable(
                "剩余窗口无法保留压缩后的关键状态",
            ));
        }
        let mut tracker = state.tracker;
        tracker.reseed_after_compaction(
            assembled.items.len(),
            assembled.unsampled_tail_span,
            estimate,
            before,
        );
        let after = tracker
            .anchor
            .map_or(estimate, |anchor| anchor.reported_tokens);
        let pass = if request.trigger == CompactionTrigger::ContextOverflow {
            state.overflow_pass.saturating_add(1)
        } else {
            0
        };
        let saved = u128::from(before.saturating_sub(after)) * 100;
        let minimum = u128::from(status.effective_window)
            * u128::from(self.config.min_overflow_reduction_percent);
        if request.cancel.is_cancelled() {
            return Err(CompactionError::Cancelled);
        }
        if prefire_prefix.is_some() {
            let level = evaluate_window_status(
                after,
                tracker.prefill_tokens,
                self.config.threshold_scope,
                model,
                self.config.auto_compact_window,
                self.config.window_thresholds(),
            )
            .level;
            if level >= WindowLevel::Compact
                || estimate >= status.hard_effective_window
                || after >= before
                || (pass >= 2 && saved < minimum)
            {
                return Ok(None);
            }
        }
        if pass >= 2 && saved < minimum {
            return Err(OverflowConvergence {
                pass,
                before_tokens: before,
                after_tokens: after,
            }
            .into());
        }
        // 逐项移交旧记录，反转后恢复原始顺序，供调用方保存审计历史。
        let mut replaced_items = Vec::with_capacity(ctx.len());
        while let Some(item) = ctx.pop() {
            replaced_items.push(item);
        }
        replaced_items.reverse();
        ctx.extend(assembled.items);
        state.record_compaction_committed(
            tracker,
            request.now,
            model.compaction_hash.clone(),
            pass,
            request.trigger,
            generated.kind,
        );
        state.seed_token_cache(ctx, bpt, estimate);
        Ok(Some(CompactionOutcome {
            version: VERSION,
            kind: generated.kind,
            before_tokens: before,
            after_tokens: after,
            usage,
            replaced_items,
            retained_tail_items: assembled.retained_tail_items,
            reconstructed_items: assembled.reconstructed_items,
            used_reconstruction_fallback: assembled.used_reconstruction_fallback,
            duration_ms: DurationMs::from(started.elapsed()),
            summary,
        }))
    }
}

impl CompactionStrategy for V1CompactionStrategy {
    type Prefire = PrefireSlot;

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
        let active = estimate_active_tokens_cached(ctx, state, model.effective_bytes_per_token());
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
        state: &mut CompactionState,
        model: &ModelWindowSpec,
    ) -> ProjectedContext<'a> {
        project_context_for_request_cached(
            ctx,
            state,
            model,
            self.config.pruning,
            self.config.image_budget,
        )
    }

    fn evaluate_model_switch(
        &self,
        ctx: &Context,
        state: &CompactionState,
        prev_model: &ModelWindowSpec,
        next_model: &ModelWindowSpec,
    ) -> ModelSwitchAction {
        evaluate_model_switch(ctx, state, prev_model, next_model, &self.config)
    }

    fn compact<'a>(
        &'a self,
        ctx: &'a mut Context,
        state: &'a mut CompactionState,
        request: CompactionRequest<'a>,
        usage_out: &'a mut Usage,
    ) -> BoxFuture<'a, Result<CompactionOutcome, CompactionError>> {
        Box::pin(async move {
            let started = Instant::now();
            if request.trigger.is_auto() {
                state.guard.check_auto_allowed()?;
                state.rapid_refill.check_allowed()?;
            }
            let end = self.prepare(ctx, state, &request).inspect_err(|error| {
                if request.trigger.is_auto() {
                    state.guard.on_compaction_error(error);
                }
            })?;
            let mut usage = Usage::default();
            let generated = {
                // 只投影可见历史，避免待处理输入引发裁剪、丢失或被提前写入摘要。
                let prefix;
                let source = if end == ctx.len() {
                    &*ctx
                } else {
                    prefix =
                        Context::from_conversations(ctx.conversations().split_at(end).0.to_vec());
                    &prefix
                };
                let projection = project_context_for_request(
                    source,
                    state,
                    request.model,
                    self.config.pruning,
                    self.config.image_budget,
                );
                let mut sampling = Sampling {
                    sampler: &self.sampler,
                    request: &request,
                    deadline: deadline(started, &self.config)?,
                    usage: &mut usage,
                };
                let before = estimate_items_tokens(
                    &projection.items,
                    request.model.effective_bytes_per_token(),
                );
                let mut capability = state.native_capability(request.model);
                let result = generate(
                    &mut sampling,
                    &projection.items,
                    before,
                    &self.config,
                    &mut capability,
                )
                .await;
                if capability != request.model.native_compaction {
                    state.native_fallback = Some((request.model.clone(), capability));
                }
                result
            };
            *usage_out += usage;
            let result = generated
                .and_then(|generated| {
                    self.commit(
                        ctx,
                        state,
                        &request,
                        Candidate {
                            generated,
                            prefire_prefix: None,
                            usage,
                            started,
                        },
                    )
                })
                .and_then(|out| out.ok_or(CompactionError::NotCompactable("前台压缩未提交")));
            result.inspect_err(|error| {
                if request.trigger.is_auto() {
                    state.guard.on_compaction_error(error);
                }
            })
        })
    }

    fn deterministic_truncate(
        &self,
        ctx: &mut Context,
        state: &mut CompactionState,
        request: &CompactionRequest<'_>,
    ) -> Result<CompactionOutcome, CompactionError> {
        let started = Instant::now();
        // 确定性截断无需模型权限，连续快速回填仍应熔断。
        if request.trigger.is_auto() {
            state.rapid_refill.check_allowed()?;
        }
        let end = self.prepare(ctx, state, request)?;
        let before = self.evaluate(ctx, state, request.model).active_tokens;
        let generated = deterministic(ctx.conversations().split_at(end).0, request, before)?;
        self.commit(
            ctx,
            state,
            request,
            Candidate {
                generated,
                prefire_prefix: None,
                usage: Usage::default(),
                started,
            },
        )
        .inspect_err(|error| {
            if request.trigger.is_auto() {
                state.guard.on_compaction_error(error);
            }
        })?
        .ok_or(CompactionError::NotCompactable("确定性压缩未提交"))
    }

    fn try_start_prefire(
        &self,
        ctx: &Context,
        state: &CompactionState,
        request: PrefireRequest<'_>,
    ) -> Result<Option<PrefireSlot>, CompactionError> {
        let PrefireRequest {
            model,
            endpoint,
            system_prompt,
            tools,
            transport,
            now,
        } = request;
        if !self.config.enabled
            || !self.config.prefire.enabled
            || !state.guard.is_auto_allowed()
            || state.rapid_refill.check_allowed().is_err()
            || find_incompatible_native_protocol(ctx, model).is_some()
        {
            return Ok(None);
        }
        validate_model(model, &endpoint.base_url)?;
        let status = self.evaluate(ctx, state, model);
        if status.active_tokens < status.prefire_threshold || status.level >= WindowLevel::Compact {
            return Ok(None);
        }
        let bpt = model.effective_bytes_per_token();
        let end = summary_end(ctx.conversations(), state.tracker.sampled_through_len);
        let visible = ctx.conversations().split_at(end).0;
        let Some(prefix_len) =
            select_prefire_prefix_len(visible, self.config.prefire.split_fraction, bpt)
        else {
            return Ok(None);
        };
        let prefix = visible.split_at(prefix_len).0;
        let pre_tokens = estimate_items_tokens(prefix, bpt);
        if pre_tokens.saturating_mul(3) < status.active_tokens
            || prefix.iter().all(is_retained_leading_prefix)
            || ctx
                .last_compaction_index()
                .is_some_and(|idx| idx >= prefix_len)
        {
            return Ok(None);
        }
        let meta = PrefireMeta {
            context_version: state.context_version,
            prefix_len,
            prefix_fingerprint: fingerprint_items(prefix)?,
            model: model.clone(),
        };
        let config = self.config;
        let deadline = deadline(Instant::now(), &config)?;
        let sampler = self.sampler.clone();
        let mut capability = state.native_capability(model);
        let model = model.clone();
        let history = Context::from_conversations(prefix.to_vec());
        let projection = project_context_for_request(
            &history,
            state,
            &model,
            config.pruning,
            config.image_budget,
        );
        let history = match projection.items {
            Cow::Borrowed(_) => history.into_conversations(),
            Cow::Owned(projected) => projected,
        };
        let (tx, rx) = oneshot::channel();
        let cancel = CancellationToken::new();
        let task_cancel = cancel.clone();
        tokio::spawn(async move {
            let request = CompactionRequest {
                trigger: CompactionTrigger::ThresholdReached,
                model: &model,
                endpoint: &endpoint,
                system_prompt: system_prompt.as_deref(),
                tools: tools.as_ref(),
                transport: &transport,
                custom_instructions: None,
                carryover: None,
                reconstruction: None,
                now,
                cancel: task_cancel,
                require_portable_summary: false,
            };
            let mut usage = Usage::default();
            let mut sampling = Sampling {
                sampler: &sampler,
                request: &request,
                deadline,
                usage: &mut usage,
            };
            let projected_tokens = estimate_items_tokens(&history, bpt);
            let generated = generate(
                &mut sampling,
                &history,
                projected_tokens,
                &config,
                &mut capability,
            )
            .await;
            if tx
                .send(PrefireResult {
                    generated,
                    usage,
                    capability,
                })
                .is_err()
            {
                tracing::debug!("后台压缩槽已释放");
            }
        });
        Ok(Some(PrefireSlot { meta, rx, cancel }))
    }

    fn try_install_prefire<'a>(
        &'a self,
        ctx: &'a mut Context,
        state: &'a mut CompactionState,
        mut slot: PrefireSlot,
        request: &'a CompactionRequest<'a>,
        usage_out: &'a mut Usage,
    ) -> BoxFuture<'a, Result<Option<CompactionOutcome>, CompactionError>> {
        Box::pin(async move {
            let started = Instant::now();
            if request.cancel.is_cancelled() {
                slot.discard_ready(usage_out);
                return Err(CompactionError::Cancelled);
            }
            let suppressed = request.trigger.is_auto()
                && (!state.guard.is_auto_allowed() || state.rapid_refill.check_allowed().is_err());
            if suppressed
                || request.trigger == CompactionTrigger::ModelSwitch
                || request
                    .custom_instructions
                    .is_some_and(|s| !s.trim().is_empty())
                || !slot.matches_current(ctx, state, request.model)?
                || ctx
                    .last_compaction_index()
                    .is_some_and(|idx| idx >= slot.meta.prefix_len)
            {
                slot.discard_ready(usage_out);
                return Ok(None);
            }
            let end = self
                .prepare(ctx, state, request)
                .inspect_err(|_| slot.discard_ready(usage_out))?;
            if slot.meta.prefix_len > end {
                slot.discard_ready(usage_out);
                return Ok(None);
            }
            let wait = Duration::from_millis(self.config.prefire.wait_timeout_ms);
            let Some(PrefireResult {
                generated,
                usage,
                capability,
            }) = slot.take_ready(wait, &request.cancel, usage_out).await?
            else {
                return Ok(None);
            };
            if capability != request.model.native_compaction {
                state.native_fallback = Some((request.model.clone(), capability));
            }
            let generated = match generated {
                Ok(ready) => ready,
                Err(CompactionError::Sampler(error)) => {
                    let kind = error.canonical_kind();
                    // 凭据、额度和限流问题不会因切到前台而消失，直接交给调用方处理。
                    if [
                        CanonicalErrorKind::AuthError,
                        CanonicalErrorKind::PermissionDenied,
                        CanonicalErrorKind::QuotaOrBalance,
                        CanonicalErrorKind::RateLimit,
                    ]
                    .contains(&kind)
                    {
                        if request.trigger.is_auto() {
                            state.guard.record_failure(kind);
                        }
                        return Err(CompactionError::Sampler(error));
                    }
                    tracing::warn!(?kind, "后台采样失败，回退到前台压缩");
                    return Ok(None);
                }
                Err(error) => {
                    tracing::warn!(%error, "后台压缩未生成可用结果");
                    return Ok(None);
                }
            };
            if request.require_portable_summary && generated.item.summary.is_none() {
                return Ok(None);
            }
            self.commit(
                ctx,
                state,
                request,
                Candidate {
                    generated,
                    prefire_prefix: Some(slot.meta.prefix_len),
                    usage,
                    started,
                },
            )
        })
    }
}

fn validate_model(
    model: &ModelWindowSpec,
    endpoint: &aelita_sampler::EndpointUrl,
) -> Result<(), CompactionError> {
    let supported = match model.native_compaction {
        NativeCompactionCapability::None => true,
        NativeCompactionCapability::ResponsesEndpoint
        | NativeCompactionCapability::ResponsesTrigger => {
            model.protocol == ApiProtocol::OpenAiResponses
        }
        NativeCompactionCapability::AnthropicMessages => {
            model.protocol == ApiProtocol::AnthropicMessages
        }
    };
    if !supported || model.bytes_per_token == 0 || endpoint.as_str() != model.endpoint_url.as_str()
    {
        return Err(CompactionError::InvalidConfig(
            "模型、压缩能力、估算比例或端点不一致".into(),
        ));
    }
    Ok(())
}

fn deadline(started: Instant, config: &V1Config) -> Result<Option<Instant>, CompactionError> {
    config
        .wall_clock_budget()
        .map(|budget| {
            started
                .checked_add(budget)
                .ok_or_else(|| CompactionError::InvalidConfig("压缩时限超出范围".into()))
        })
        .transpose()
}
