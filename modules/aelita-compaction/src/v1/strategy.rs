//! V1 真实上下文压缩策略实现（直连 `aelita-protocol-serialization` 与 `aelita-sampler`）。

use std::fmt::{self, Debug, Formatter};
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
use aelita_types::id::{CompactionSummaryText, DurationMs, MaxOutputTokens, TokenCount};
use aelita_types::openai::responses::{CompactItem, OutputItem};
use aelita_types::protocol::{ApiProtocol, ReasoningEffort, Usage};
use bytes::Bytes;
use futures::future::BoxFuture;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

use crate::error::CompactionError;
use crate::reconstruct::{
    ContextReconstructor, DefaultContextReconstructor, ReconstructionInput, ReconstructionOutput,
};
use crate::strategy::CompactionStrategy;
use crate::types::{
    CompactionOutcome, CompactionRequest, CompactionState, ModelSwitchAction, ModelWindowSpec,
    NativeCompactionCapability, OwnedCompactionSystemPrompt, OwnedCompactionTools,
    PrefireRequest, ProjectedContext, WindowLevel, WindowStatus,
};
use crate::util::fingerprint::fingerprint_items;
use crate::util::grouping::{repair_tool_pairs, synthetic_compaction_user};
use crate::util::guard::{CompactionFailureClass, CompactionGuard, classify_model_error};
use crate::util::projection::{
    HARD_CLEAR_TOOL_PLACEHOLDER, SOFT_TRIM_SEPARATOR, project_context_for_request,
};
use crate::util::summary::clean_compaction_summary;
use crate::util::token::{
    estimate_active_tokens, estimate_items_tokens, evaluate_window_status,
    reseed_tokens_after_compaction,
};
use crate::util::truncation::build_deterministic_fallback_summary;
use crate::v1::VERSION;
use crate::v1::assemble::{AssembleParams, assemble_compacted_context, is_retained_leading_prefix};
use crate::v1::config::{LadderStage, V1Config};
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

/// V1 支持的全部压缩形态。
pub const V1_SUPPORTED_KINDS: &[CompactionKind] = &[
    CompactionKind::Summary,
    CompactionKind::NativeResponses,
    CompactionKind::NativeAnthropic,
    CompactionKind::Truncation,
];

/// 单次压缩内部重试默认退避间隔（秒）。
const RETRY_DELAY_SECS: u64 = 3;

/// Stage-4 确定性截断降级摘要最小字节预算（20 KB）。
const DEFAULT_DETERMINISTIC_FALLBACK_MIN_BYTES: usize = 20_000;

/// Stage-4 确定性截断降级摘要最大字节预算（400 KB）。
const DEFAULT_DETERMINISTIC_FALLBACK_MAX_BYTES: usize = 400_000;

/// 无显式墙钟预算时的默认单次压缩流空闲超时（120 秒）。
const DEFAULT_COMPACTION_IDLE_TIMEOUT: Duration = Duration::from_secs(120);

/// 无显式墙钟预算时的默认单次压缩总等待超时（300 秒）。
const DEFAULT_COMPACTION_WAIT_TIMEOUT: Duration = Duration::from_secs(300);

/// Anthropic Messages 标准协议版本头。
const ANTHROPIC_VERSION_HEADER: (&str, &str) = ("anthropic-version", "2023-06-01");

/// 生成的压缩产物及其累计 Token 用量。
struct GeneratedCompaction {
    kind: CompactionKind,
    item: CompactionItem,
    summary: Option<CompactionSummaryText>,
    usage: Usage,
}

/// 第 1 代生产级上下文压缩策略（无锁、`Send + Sync`、可跨会话共享，按 C4 故意不派生 `Clone`）。
pub struct V1CompactionStrategy {
    pub config: V1Config,
    pub sampler: SamplerMailAddr,
    /// 可插拔压缩后上下文重建器（默认 `DefaultContextReconstructor`）。
    pub reconstructor: Arc<dyn ContextReconstructor>,
    /// 压缩采样请求是否使用 SSE 流式响应（默认 `true`）。
    pub stream: bool,
    /// 本地摘要压缩请求的推理配置（默认关闭原生思考，避免与 `<analysis>` 草稿区双重消耗输出预算与墙钟超时）。
    pub reasoning: Option<ReasoningConfig>,
    /// 附加在压缩 HTTP 请求上的非认证自定义请求头（共享不可变切片，后台预压缩零深拷贝）。
    pub extra_headers: Arc<[(String, String)]>,
}

impl Debug for V1CompactionStrategy {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("V1CompactionStrategy")
            .field("config", &self.config)
            .field("stream", &self.stream)
            .field("reasoning", &self.reasoning)
            .field("extra_headers", &self.extra_headers)
            .finish_non_exhaustive()
    }
}

impl V1CompactionStrategy {
    /// 构造默认流式 V1 压缩策略（使用默认预算化上下文重建器，默认关闭本地摘要原生思考）。
    #[must_use]
    pub fn new(config: V1Config, sampler: SamplerMailAddr) -> Self {
        let reconstructor: Arc<dyn ContextReconstructor> =
            Arc::new(DefaultContextReconstructor::new(config.reconstruction));
        Self {
            config,
            sampler,
            reconstructor,
            stream: true,
            reasoning: Some(ReasoningConfig::Disabled),
            extra_headers: Arc::from([]),
        }
    }

    /// 内部共享构造后台预压缩任务句柄（仅递增 `Arc` 引用计数与拷贝值类型配置，零深拷贝）。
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

    /// 跨模型/跨厂商切换前预检：按配置判断是否需先以原模型生成便携摘要压缩。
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

    /// 零锁启动投机后台预压缩（水位达 `Prefire` 且未达 `Compact`、未抑制、前缀可对齐切分时生效）。
    ///
    /// 配置非法按 C2 严重错误直接返回 `Err(CompactionError::InvalidConfig)`；
    /// 正常未达水位、已抑制或不可切分返回 `Ok(None)`。
    /// 返回的 [`PrefireSlot`] 由调用方单任务独占持有，`Drop` 时自动取消在飞请求。
    pub fn try_start_prefire(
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
        let prefix_fingerprint = fingerprint_items(prefix_slice);
        let pre_tokens = estimate_items_tokens(prefix_slice, bpt);

        let meta = PrefireMeta {
            context_version: state.context_version,
            prefix_len,
            prefix_fingerprint,
            model_id: model.model_id.clone(),
            protocol: model.protocol,
            endpoint_url: model.endpoint_url.clone(),
            pre_tokens,
        };

        let mut prefix_ctx = Context::from_conversations(prefix_slice.to_vec());
        let strategy = self.share_for_prefire();
        let owned_model = model.clone();
        let cancel = CancellationToken::new();
        let task_cancel = cancel.clone();
        let (tx, rx) = oneshot::channel();

        tokio::spawn(async move {
            let started_at = Instant::now();
            let deadline = strategy.config.wall_clock_budget().map(|d| started_at + d);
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
            let res = strategy
                .generate_compaction_item(&mut prefix_ctx, &req, pre_tokens, deadline)
                .await
                .map(|generated| PrefireReady {
                    kind: generated.kind,
                    compaction_item: generated.item,
                    summary: generated.summary,
                    usage: generated.usage,
                });
            if let Err(_unsent) = tx.send(res) {
                tracing::debug!("prefire receiver dropped before background compaction completed");
            }
        });

        Ok(Some(PrefireSlot::new(meta, rx, cancel)))
    }

    /// 零锁验收并安装后台预压缩产物：严格校验四元组与 `blake3` 前缀指纹，
    /// 校验通过后原子替换 `..prefix_len` 并无损拼接后台运行期新增的精确实时后缀 `prefix_len..`
    /// （附带 `V1_TAIL_RETENTION_NOTICE` 事实说明与上下文重建）。
    ///
    /// 任意失配、超时、便携性不满足或失败均记录诊断并返回 `None`，由调用方回退前台 [`CompactionStrategy::compact`]。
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
        let wait = Duration::from_millis(self.config.prefire.wait_timeout_ms);
        let (meta, ready) = slot.take_ready(wait).await?;
        if request.require_portable_summary && ready.compaction_item.text_summary().is_none() {
            return None;
        }

        // 等待后再次确认上下文未被并发改写或切模型。
        if request.cancel.is_cancelled()
            || meta.context_version != state.context_version
            || ctx.len() < meta.prefix_len
            || ctx
                .conversations()
                .get(..meta.prefix_len)
                .is_none_or(|p| fingerprint_items(p) != meta.prefix_fingerprint)
        {
            return None;
        }

        let bpt = request.model.effective_bytes_per_token();
        let before_tokens = estimate_active_tokens(ctx.conversations(), &state.tracker, bpt);

        let mut prefix_end = 0_usize;
        while prefix_end < meta.prefix_len
            && let Some(item) = ctx.conversations().get(prefix_end)
            && is_retained_leading_prefix(item)
        {
            prefix_end = prefix_end.saturating_add(1);
        }
        let (leading_prefix, _) = ctx.conversations().split_at(prefix_end);
        let (_, live_suffix) = ctx.conversations().split_at(meta.prefix_len);
        let live_suffix_len = live_suffix.len();

        let has_snapshot = request
            .reconstruction
            .is_some_and(|snapshot| !snapshot.is_empty());
        let has_carryover = request.carryover.is_some_and(|c| !c.is_empty());
        let recon_out = if has_snapshot || has_carryover {
            let recon_input = ReconstructionInput {
                snapshot: request.reconstruction,
                carryover: request.carryover,
                retained_tail: live_suffix,
                bytes_per_token: bpt,
                now: request.now,
            };
            match self.reconstructor.reconstruct(&recon_input) {
                Ok(out) => out,
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "context reconstructor failed during prefire install, degrading to fallback"
                    );
                    self.reconstructor.reconstruct_fallback(&recon_input)
                }
            }
        } else {
            ReconstructionOutput::default()
        };
        let reconstructed_items = recon_out.items.len();
        let used_reconstruction_fallback = recon_out.used_fallback;

        let mut new_items = Vec::with_capacity(
            leading_prefix
                .len()
                .saturating_add(live_suffix_len)
                .saturating_add(reconstructed_items)
                .saturating_add(3),
        );
        new_items.extend_from_slice(leading_prefix);
        new_items.push(ConversationItem::Compaction(ready.compaction_item));
        let mut first_unsampled_pos: Option<usize> = None;
        if live_suffix_len > 0 {
            new_items.push(synthetic_compaction_user(
                "notice",
                "tail_retention",
                V1_TAIL_RETENTION_NOTICE,
                SyntheticReason::CompactionMeta,
                request.now,
            ));
            let live_suffix_start = new_items.len();
            new_items.extend_from_slice(live_suffix);
            if state.tracker.sampled_through_len < ctx.len() {
                let offset = state
                    .tracker
                    .sampled_through_len
                    .saturating_sub(meta.prefix_len);
                first_unsampled_pos = Some(live_suffix_start.saturating_add(offset));
            }
        }
        new_items.extend(recon_out.items);
        let is_auto_trigger = matches!(
            request.trigger,
            CompactionTrigger::ThresholdReached | CompactionTrigger::ContextOverflow
        );
        if is_auto_trigger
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

        let mut replaced_items = Vec::with_capacity(ctx.len());
        while let Some(item) = ctx.pop() {
            replaced_items.push(item);
        }
        replaced_items.reverse();
        ctx.extend(new_items);

        let new_base_estimate = estimate_items_tokens(ctx.conversations(), bpt);
        state.record_compaction_committed(
            ctx.len(),
            unsampled_tail_span,
            new_base_estimate,
            before_tokens,
            request.now,
            request.model.compaction_hash.as_ref().map(Arc::clone),
        );
        state.rapid_refill.record_compaction_committed();
        let after_tokens = state
            .tracker
            .anchor
            .map_or(new_base_estimate, |a| a.reported_tokens);

        Some(CompactionOutcome {
            version: VERSION,
            kind: ready.kind,
            before_tokens,
            after_tokens,
            usage: ready.usage,
            replaced_items,
            retained_tail_items: live_suffix_len,
            reconstructed_items,
            used_reconstruction_fallback,
            duration_ms: DurationMs::from(started_at.elapsed()),
            summary: ready.summary,
        })
    }

    async fn execute_compact(
        &self,
        ctx: &mut Context,
        state: &mut CompactionState,
        request: CompactionRequest<'_>,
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

        let is_auto = matches!(
            request.trigger,
            CompactionTrigger::ThresholdReached | CompactionTrigger::ContextOverflow
        );
        let is_overflow = request.trigger == CompactionTrigger::ContextOverflow;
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

        let deadline = self.config.wall_clock_budget().map(|dur| started_at + dur);

        let generation_result = self
            .generate_compaction_item(ctx, &request, before_tokens, deadline)
            .await;

        let GeneratedCompaction {
            kind,
            item: compaction_item,
            summary: summary_text,
            usage: compaction_usage,
        } = match generation_result {
            Ok(outcome) => outcome,
            Err(err) => {
                if is_auto {
                    record_guard_failure(&mut state.guard, &err);
                }
                return Err(err);
            }
        };

        let assembled = assemble_compacted_context(AssembleParams {
            original: ctx.conversations(),
            compaction_item,
            tail_retention: self.config.tail_retention,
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
        let estimate_at_last = state.tracker.anchor.map_or(0, |a| a.estimate_at_anchor);
        let projected_after_tokens =
            reseed_tokens_after_compaction(new_base_estimate, before_tokens, estimate_at_last);

        // L4 溢出多 Pass 收敛性证明（Pass >= 2 必须证明真实净缩减达到最低比例，否则原子回滚并置粘性抑制）。
        if is_overflow
            && next_overflow_pass >= 2
            && self.config.min_overflow_reduction_percent > 0
            && before_tokens > 0
        {
            let saved = before_tokens.saturating_sub(projected_after_tokens);
            let min_pct = u128::from(self.config.min_overflow_reduction_percent);
            if u128::from(saved).saturating_mul(100)
                < u128::from(before_tokens).saturating_mul(min_pct)
            {
                state
                    .guard
                    .record_failure(CompactionFailureClass::SizeOrSchema);
                return Err(CompactionError::OverflowConvergenceFailed {
                    pass: next_overflow_pass,
                    before_tokens,
                    after_tokens: projected_after_tokens,
                });
            }
        }

        // 零拷贝移出原历史条目，零克隆且复用 `Context` 底层容量。
        let mut replaced_items = Vec::with_capacity(ctx.len());
        while let Some(item) = ctx.pop() {
            replaced_items.push(item);
        }
        replaced_items.reverse();
        ctx.extend(assembled.items);

        state.record_compaction_committed(
            ctx.len(),
            assembled.unsampled_tail_span,
            new_base_estimate,
            before_tokens,
            request.now,
            request.model.compaction_hash.as_ref().map(Arc::clone),
        );
        if is_overflow {
            state.overflow_pass = next_overflow_pass;
        } else {
            state.overflow_pass = 0;
        }
        if request.trigger == CompactionTrigger::Manual {
            state.rapid_refill.reset();
        } else if is_auto {
            state.rapid_refill.record_compaction_committed();
        }

        let after_tokens = state
            .tracker
            .anchor
            .map_or(new_base_estimate, |a| a.reported_tokens);

        Ok(CompactionOutcome {
            version: VERSION,
            kind,
            before_tokens,
            after_tokens,
            usage: compaction_usage,
            replaced_items,
            retained_tail_items: assembled.retained_tail_items,
            reconstructed_items: assembled.reconstructed_items,
            used_reconstruction_fallback: assembled.used_reconstruction_fallback,
            duration_ms: DurationMs::from(started_at.elapsed()),
            summary: summary_text,
        })
    }

    async fn generate_compaction_item(
        &self,
        ctx: &mut Context,
        request: &CompactionRequest<'_>,
        before_tokens: u64,
        deadline: Option<Instant>,
    ) -> Result<GeneratedCompaction, CompactionError> {
        let mut total_usage = Usage::default();
        // 1. 尝试协议原生服务端压缩（直接零拷贝借用 `&Context` 序列化；Responses V2 不支持时回退 V1）
        if !request.require_portable_summary {
            match (request.model.protocol, request.model.native_compaction) {
                (ApiProtocol::OpenAiResponses, NativeCompactionCapability::ResponsesTrigger) => {
                    if let Some(mut native_res) = self
                        .try_native_responses(
                            ctx,
                            request,
                            RequestMode::CompactTrigger,
                            deadline,
                            &mut total_usage,
                        )
                        .await?
                    {
                        native_res.usage = total_usage;
                        return Ok(native_res);
                    }
                    if let Some(mut native_res) = self
                        .try_native_responses(
                            ctx,
                            request,
                            RequestMode::Compact,
                            deadline,
                            &mut total_usage,
                        )
                        .await?
                    {
                        native_res.usage = total_usage;
                        return Ok(native_res);
                    }
                }
                (ApiProtocol::OpenAiResponses, NativeCompactionCapability::ResponsesEndpoint) => {
                    if let Some(mut native_res) = self
                        .try_native_responses(
                            ctx,
                            request,
                            RequestMode::Compact,
                            deadline,
                            &mut total_usage,
                        )
                        .await?
                    {
                        native_res.usage = total_usage;
                        return Ok(native_res);
                    }
                }
                (ApiProtocol::AnthropicMessages, NativeCompactionCapability::AnthropicMessages) => {
                    if let Some(mut native_res) = self
                        .try_native_anthropic(ctx, request, deadline, &mut total_usage)
                        .await?
                    {
                        native_res.usage = total_usage;
                        return Ok(native_res);
                    }
                }
                _ => {}
            }
        }

        // 2. 本地摘要四阶降级阶梯（Verbatim 零拷贝快路径 → VerbatimFitted → Lossy → DeterministicTruncation）
        let mut res = self
            .run_local_summary_ladder(ctx, request, before_tokens, deadline, &mut total_usage)
            .await?;
        res.usage = total_usage;
        Ok(res)
    }

    async fn try_native_responses(
        &self,
        ctx: &Context,
        request: &CompactionRequest<'_>,
        mode: RequestMode<'_>,
        deadline: Option<Instant>,
        total_usage: &mut Usage,
    ) -> Result<Option<GeneratedCompaction>, CompactionError> {
        let max_out = request.model.max_output_tokens;
        let tools_cfg = if matches!(mode, RequestMode::CompactTrigger) {
            request
                .tools
                .filter(|t| t.defs.tool_len() > 0)
                .map(|t| ToolsConfig::from_custom(t.defs))
        } else {
            None
        };
        let body = self.serialize_compaction_body(ctx, request, max_out, tools_cfg, mode)?;
        let resp = match self
            .send_serialized_call(body, request, mode, deadline)
            .await
        {
            Ok(r) => {
                if let Some(u) = r.usage {
                    *total_usage += u;
                }
                r
            }
            Err(CompactionError::Model(err))
                if matches!(
                    err.kind,
                    ModelErrorKind::BadRequest | ModelErrorKind::ModelNotFound
                ) =>
            {
                return Ok(None);
            }
            Err(err) => return Err(err),
        };

        let mut compact_items = Vec::new();
        for item in &resp.items {
            if let ConversationItem::ResponsesOutput(history) = item {
                for out in history.output.iter() {
                    if let OutputItem::Compaction(c) = out {
                        compact_items.push(CompactItem::Compaction {
                            id: c.id.clone(),
                            encrypted_content: c.encrypted_content.clone(),
                        });
                    }
                }
            }
        }

        if compact_items.is_empty() {
            return Ok(None);
        }

        let origin = CompactionOrigin::new(
            request.model.protocol,
            request.model.endpoint_url.clone(),
            request.model.model_id.clone(),
        );
        let native = NativeCompaction::responses(origin, compact_items);
        let pre_tokens = to_optional_token_count(estimate_items_tokens(
            ctx.conversations(),
            request.model.effective_bytes_per_token(),
        ));

        Ok(Some(GeneratedCompaction {
            kind: CompactionKind::NativeResponses,
            item: CompactionItem::native(native, Some(request.now), pre_tokens),
            summary: None,
            usage: Usage::default(),
        }))
    }

    async fn try_native_anthropic(
        &self,
        ctx: &Context,
        request: &CompactionRequest<'_>,
        deadline: Option<Instant>,
        total_usage: &mut Usage,
    ) -> Result<Option<GeneratedCompaction>, CompactionError> {
        let max_out = request.model.max_output_tokens;
        let tools_cfg = request
            .tools
            .filter(|t| t.defs.tool_len() > 0)
            .map(|t| ToolsConfig::from_custom(t.defs));
        let body =
            self.serialize_compaction_body(ctx, request, max_out, tools_cfg, RequestMode::Compact)?;
        let resp = match self
            .send_serialized_call(body, request, RequestMode::Compact, deadline)
            .await
        {
            Ok(r) => {
                if let Some(u) = r.usage {
                    *total_usage += u;
                }
                r
            }
            Err(CompactionError::Model(err))
                if matches!(
                    err.kind,
                    ModelErrorKind::BadRequest | ModelErrorKind::ModelNotFound
                ) =>
            {
                return Ok(None);
            }
            Err(err) => return Err(err),
        };

        let mut found_block = None;
        for item in &resp.items {
            if let ConversationItem::Assistant(assistant) = item
                && let Some(blocks) = assistant.messages_content.as_ref()
            {
                for block in blocks.iter() {
                    if let MessagesContentBlock::Compaction(c) = block {
                        found_block = Some(c.clone());
                    }
                }
            }
        }

        let Some(block) = found_block else {
            return Ok(None);
        };

        let summary_opt = match block.content.as_deref() {
            Some(t) => match CompactionSummaryText::try_new(Arc::<str>::from(t)) {
                Ok(summary) => Some(summary),
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "anthropic native compaction block returned invalid or blank summary text"
                    );
                    None
                }
            },
            None => None,
        };
        let origin = CompactionOrigin::new(
            request.model.protocol,
            request.model.endpoint_url.clone(),
            request.model.model_id.clone(),
        );
        let native = NativeCompaction::anthropic(origin, block);
        let pre_tokens = to_optional_token_count(estimate_items_tokens(
            ctx.conversations(),
            request.model.effective_bytes_per_token(),
        ));

        let comp_item = match summary_opt.clone() {
            Some(summary) => {
                CompactionItem::native_with_summary(native, summary, Some(request.now), pre_tokens)
            }
            None => CompactionItem::native(native, Some(request.now), pre_tokens),
        };

        Ok(Some(GeneratedCompaction {
            kind: CompactionKind::NativeAnthropic,
            item: comp_item,
            summary: summary_opt,
            usage: Usage::default(),
        }))
    }

    async fn run_local_summary_ladder(
        &self,
        ctx: &mut Context,
        request: &CompactionRequest<'_>,
        before_tokens: u64,
        deadline: Option<Instant>,
        total_usage: &mut Usage,
    ) -> Result<GeneratedCompaction, CompactionError> {
        let cw = u64::from(request.model.context_window.into_inner());
        let bpt = request.model.effective_bytes_per_token();
        let tool_tokens = match request.tools {
            Some(tools) => tools.estimated_tokens(bpt),
            None => 0,
        };
        let system_prompt_tokens = match request.system_prompt {
            Some(sys) => sys.estimated_tokens(bpt),
            None => 0,
        };
        let summary_reserve = self
            .config
            .summary_reserve_tokens
            .min(u64::from(request.model.max_output_tokens.into_inner()));
        let fitted_budget = cw
            .saturating_sub(summary_reserve)
            .saturating_sub(system_prompt_tokens)
            .saturating_sub(tool_tokens)
            .max(1_024);
        let lossy_budget = (cw.saturating_mul(7) / 10).max(1_024);
        let has_prior_summary = ctx
            .conversations()
            .iter()
            .any(ConversationItem::is_compaction);
        let has_reconstruction = request
            .reconstruction
            .is_some_and(|snapshot| !snapshot.is_empty());
        let already_had_omissions = has_omitted_tool_placeholder(ctx.conversations());
        let summary_max_out = match u32::try_from(summary_reserve.max(1)) {
            Ok(reserve_u32) => match MaxOutputTokens::try_new(reserve_u32) {
                Ok(v) => v,
                Err(err) => {
                    tracing::warn!(
                        reserve = reserve_u32,
                        error = %err,
                        "summary_reserve_tokens rejected, using model max_output_tokens"
                    );
                    request.model.max_output_tokens
                }
            },
            Err(err) => {
                tracing::warn!(
                    summary_reserve,
                    error = %err,
                    "summary_reserve_tokens exceeds u32, using model max_output_tokens"
                );
                request.model.max_output_tokens
            }
        };

        let start_stage = if before_tokens > fitted_budget {
            LadderStage::VerbatimFitted
        } else {
            LadderStage::Verbatim
        };

        let stages = match start_stage {
            LadderStage::Verbatim => [
                LadderStage::Verbatim,
                LadderStage::VerbatimFitted,
                LadderStage::Lossy,
            ]
            .as_slice(),
            _ => [LadderStage::VerbatimFitted, LadderStage::Lossy].as_slice(),
        };

        let mut last_overflow = false;
        for &stage in stages {
            if request.cancel.is_cancelled() {
                return Err(CompactionError::Cancelled);
            }

            let active_tools = request
                .tools
                .filter(|t| t.defs.tool_len() > 0)
                .map(|t| t.defs);
            let stage_has_tools = active_tools.is_some()
                && !matches!(
                    stage,
                    LadderStage::Lossy | LadderStage::DeterministicTruncation
                );
            let stage_has_omissions = already_had_omissions
                || matches!(
                    stage,
                    LadderStage::VerbatimFitted
                        | LadderStage::Lossy
                        | LadderStage::DeterministicTruncation
                );
            let summary_prompt = build_v1_summary_prompt(V1SummaryPromptOptions {
                has_tools: stage_has_tools,
                has_prior_summary,
                has_reconstruction,
                has_omitted_content: stage_has_omissions,
                custom_instructions: request.custom_instructions,
            });

            // 预序列化为不可变共享 `Bytes`（`Bytes::clone` 为 O(1) 引用计数递增，重试零重序列化）：
            // Stage 1 `Verbatim` 在历史合法时直接原地 push -> 零拷贝序列化 -> pop，零 `ConversationItem` 克隆。
            let serialized_body = match stage {
                LadderStage::Verbatim => {
                    let tools_cfg = if stage_has_tools {
                        active_tools.map(ToolsConfig::from_custom)
                    } else {
                        None
                    };
                    if can_serialize_verbatim_in_place(ctx.conversations(), request.model.protocol)
                    {
                        ctx.push(make_summary_prompt_item(&summary_prompt, request.now));
                        let body_res = self.serialize_compaction_body(
                            ctx,
                            request,
                            summary_max_out,
                            tools_cfg,
                            RequestMode::Standard,
                        );
                        let _popped = ctx.pop();
                        body_res?
                    } else {
                        let input_ctx = prepare_verbatim_input(
                            ctx.conversations(),
                            request.model.protocol,
                            &summary_prompt,
                            request.now,
                        );
                        self.serialize_compaction_body(
                            &input_ctx,
                            request,
                            summary_max_out,
                            tools_cfg,
                            RequestMode::Standard,
                        )?
                    }
                }
                LadderStage::VerbatimFitted => {
                    let tools_cfg = if stage_has_tools {
                        active_tools.map(ToolsConfig::from_custom)
                    } else {
                        None
                    };
                    let input_ctx = prepare_fitted_input(
                        ctx.conversations(),
                        request.model.protocol,
                        fitted_budget,
                        bpt,
                        &summary_prompt,
                        request.now,
                    );
                    self.serialize_compaction_body(
                        &input_ctx,
                        request,
                        summary_max_out,
                        tools_cfg,
                        RequestMode::Standard,
                    )?
                }
                LadderStage::Lossy | LadderStage::DeterministicTruncation => {
                    let input_ctx = prepare_lossy_input(
                        ctx.conversations(),
                        lossy_budget,
                        bpt,
                        &summary_prompt,
                        request.now,
                    );
                    self.serialize_compaction_body(
                        &input_ctx,
                        request,
                        summary_max_out,
                        None,
                        RequestMode::Standard,
                    )?
                }
            };

            match self
                .sample_and_clean_summary(&serialized_body, request, deadline, total_usage)
                .await
            {
                Ok(summary_text) => {
                    let pre_tokens = to_optional_token_count(before_tokens);
                    let comp_item = CompactionItem::summary(
                        summary_text.clone(),
                        Some(request.now),
                        pre_tokens,
                    );
                    return Ok(GeneratedCompaction {
                        kind: CompactionKind::Summary,
                        item: comp_item,
                        summary: Some(summary_text),
                        usage: Usage::default(),
                    });
                }
                Err(CompactionError::Model(err))
                    if classify_model_error(&err) == CompactionFailureClass::SizeOrSchema =>
                {
                    last_overflow = true;
                    continue;
                }
                Err(err) => return Err(err),
            }
        }

        // Stage 4: 当所有 LLM 阶梯均因尺寸溢出失败时，退回确定性 Max-Min 公平原文截断兜底
        if last_overflow {
            let target_bytes = (cw.saturating_mul(2) / 100).saturating_mul(bpt).clamp(
                DEFAULT_DETERMINISTIC_FALLBACK_MIN_BYTES as u64,
                DEFAULT_DETERMINISTIC_FALLBACK_MAX_BYTES as u64,
            );
            let max_bytes = target_bytes as usize;
            let fallback = build_deterministic_fallback_summary(ctx.conversations(), max_bytes);
            let summary_text = CompactionSummaryText::try_new(Arc::<str>::from(fallback)).map_err(
                |validation_err| {
                    tracing::warn!(
                        error = %validation_err,
                        "deterministic fallback summary rejected by CompactionSummaryText validator"
                    );
                    CompactionError::InvalidSummary {
                        reason: "deterministic fallback summary is empty",
                    }
                },
            )?;
            let pre_tokens = to_optional_token_count(before_tokens);
            let comp_item =
                CompactionItem::summary(summary_text.clone(), Some(request.now), pre_tokens);
            return Ok(GeneratedCompaction {
                kind: CompactionKind::Truncation,
                item: comp_item,
                summary: Some(summary_text),
                usage: Usage::default(),
            });
        }

        Err(CompactionError::NotCompactable {
            reason: "all compaction stages exhausted",
        })
    }

    async fn sample_and_clean_summary(
        &self,
        serialized_body: &Bytes,
        request: &CompactionRequest<'_>,
        deadline: Option<Instant>,
        total_usage: &mut Usage,
    ) -> Result<CompactionSummaryText, CompactionError> {
        let max_attempts = self.config.max_summary_attempts.max(1);
        let mut attempt = 1_u32;

        loop {
            if request.cancel.is_cancelled() {
                return Err(CompactionError::Cancelled);
            }
            if let Some(dl) = deadline
                && Instant::now() >= dl
            {
                return Err(CompactionError::Model(ModelError {
                    kind: ModelErrorKind::Timeout,
                    http_status: None,
                    provider_code: None,
                    retry_after_ms: None,
                    message: "compaction wall-clock budget exceeded".to_owned(),
                }));
            }

            let resp = match self
                .send_serialized_call(
                    serialized_body.clone(),
                    request,
                    RequestMode::Standard,
                    deadline,
                )
                .await
            {
                Ok(r) => {
                    if let Some(u) = r.usage {
                        *total_usage += u;
                    }
                    r
                }
                Err(CompactionError::Model(err)) => {
                    let class = classify_model_error(&err);
                    match class {
                        CompactionFailureClass::Auth
                        | CompactionFailureClass::BillingOrQuota
                        | CompactionFailureClass::SizeOrSchema => {
                            return Err(CompactionError::Model(err));
                        }
                        CompactionFailureClass::Transient | CompactionFailureClass::RateLimit => {
                            if attempt >= max_attempts {
                                return Err(CompactionError::Model(err));
                            }
                            let delay_ms = err
                                .retry_after_ms
                                .map_or(RETRY_DELAY_SECS.saturating_mul(1_000), |d| d.into_inner());
                            sleep_with_cancel(Duration::from_millis(delay_ms), &request.cancel)
                                .await?;
                            attempt = attempt.saturating_add(1);
                            continue;
                        }
                    }
                }
                Err(err) => return Err(err),
            };

            let raw_text = resp.text_content();
            match clean_compaction_summary(&raw_text, self.config.min_summary_chars) {
                Ok(cleaned) => {
                    return CompactionSummaryText::try_new(Arc::<str>::from(cleaned.text))
                        .map_err(|validation_err| {
                            tracing::warn!(
                                error = %validation_err,
                                "cleaned compaction summary rejected by CompactionSummaryText validator"
                            );
                            CompactionError::InvalidSummary {
                                reason: "cleaned summary is blank",
                            }
                        });
                }
                Err(err) => {
                    if attempt >= max_attempts {
                        return Err(err);
                    }
                    sleep_with_cancel(Duration::from_secs(RETRY_DELAY_SECS), &request.cancel)
                        .await?;
                    attempt = attempt.saturating_add(1);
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
    ) -> Result<Bytes, CompactionError> {
        let mut inf = InferenceConfig::new(&request.model.model_id, max_out)
            .with_stream(self.stream)
            .with_endpoint_url(&request.model.endpoint_url);
        if matches!(mode, RequestMode::Standard)
            && let Some(reasoning) = self.reasoning
        {
            inf = inf.with_reasoning(reasoning);
        }
        if let Some(sys) = request.system_prompt {
            inf = inf.with_system(sys.prompt);
        }
        if let Some(tools) = tools_cfg {
            inf = inf.with_tools(tools);
        }

        let ser_req = SerializationRequest::new(input_ctx, &inf).with_mode(mode);
        serialize_request_bytes(request.model.protocol, &ser_req).map_err(|err| {
            CompactionError::Model(ModelError {
                kind: ModelErrorKind::BadRequest,
                http_status: None,
                provider_code: None,
                retry_after_ms: None,
                message: format!("failed to serialize compaction request: {err}"),
            })
        })
    }

    async fn send_serialized_call(
        &self,
        body: Bytes,
        request: &CompactionRequest<'_>,
        mode: RequestMode<'_>,
        deadline: Option<Instant>,
    ) -> Result<CompletedResponse, CompactionError> {
        let (path, default_headers) = route_for_protocol(request.model.protocol, mode);
        let mut headers = default_headers;
        headers.extend(self.extra_headers.iter().cloned());

        let (tx, mut rx) = mpsc::channel(256);
        let idle_timeout = deadline
            .map(|dl| {
                dl.saturating_duration_since(Instant::now())
                    .max(Duration::from_secs(1))
            })
            .unwrap_or(DEFAULT_COMPACTION_IDLE_TIMEOUT);

        let options = RequestOptions {
            response_mode: if self.stream {
                ResponseMode::SseStream
            } else {
                ResponseMode::UnaryBytes
            },
            decode: ResponseDecode::Protocol(ProtocolDecodeContext {
                protocol: request.model.protocol,
                model_id: request.model.model_id.clone(),
                reasoning_effort: ReasoningEffort::None,
            }),
            timeouts: TimeoutConfig {
                connect_timeout: Duration::from_secs(10),
                idle_timeout,
            },
            cancel_token: Some(request.cancel.clone()),
            ..RequestOptions::default()
        };

        let sampler_req = SamplerRequest::with_options(
            RequestId::now_v7(),
            Arc::clone(request.endpoint),
            HttpRequestSpec {
                path: path.to_owned(),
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

        let wait_dur = deadline
            .map(|dl| dl.saturating_duration_since(Instant::now()))
            .unwrap_or(DEFAULT_COMPACTION_WAIT_TIMEOUT);

        let received = timeout(wait_dur, async {
            while let Some(ev) = rx.recv().await {
                match ev {
                    SamplerEvent::Completed { response, .. } => return Ok(*response),
                    SamplerEvent::Failed { error, .. } => {
                        return Err(transport_error_to_compaction_error(*error));
                    }
                    _ => {}
                }
            }
            Err(CompactionError::Model(ModelError {
                kind: ModelErrorKind::StreamIncomplete,
                http_status: None,
                provider_code: None,
                retry_after_ms: None,
                message: "sampler channel closed without terminal event".to_owned(),
            }))
        })
        .await;

        match received {
            Ok(inner) => inner,
            Err(_elapsed) => Err(CompactionError::Model(ModelError {
                kind: ModelErrorKind::Timeout,
                http_status: None,
                provider_code: None,
                retry_after_ms: None,
                message: "compaction request timed out".to_owned(),
            })),
        }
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
        Box::pin(self.execute_compact(ctx, state, request))
    }

    fn evaluate_model_switch(
        &self,
        ctx: &Context,
        state: &CompactionState,
        prev_model: &ModelWindowSpec,
        next_model: &ModelWindowSpec,
    ) -> ModelSwitchAction {
        V1CompactionStrategy::evaluate_model_switch(self, ctx, state, prev_model, next_model)
    }

    fn try_start_prefire(
        &self,
        ctx: &Context,
        state: &CompactionState,
        request: PrefireRequest<'_>,
    ) -> Result<Option<PrefireSlot>, CompactionError> {
        V1CompactionStrategy::try_start_prefire(self, ctx, state, request)
    }

    fn try_install_prefire<'a>(
        &'a self,
        ctx: &'a mut Context,
        state: &'a mut CompactionState,
        slot: PrefireSlot,
        request: &'a CompactionRequest<'a>,
    ) -> BoxFuture<'a, Option<CompactionOutcome>> {
        Box::pin(V1CompactionStrategy::try_install_prefire(
            self, ctx, state, slot, request,
        ))
    }
}

fn route_for_protocol(
    protocol: ApiProtocol,
    mode: RequestMode<'_>,
) -> (&'static str, Vec<(String, String)>) {
    match protocol {
        ApiProtocol::OpenAiChatCompletions => ("/v1/chat/completions", Vec::new()),
        ApiProtocol::OpenAiResponses => match mode {
            RequestMode::Compact => ("/v1/responses/compact", Vec::new()),
            _ => ("/v1/responses", Vec::new()),
        },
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
        CompactionError::Model(model_err) => {
            guard.record_failure(classify_model_error(model_err));
        }
        CompactionError::InvalidSummary { .. } => {
            guard.record_failure(CompactionFailureClass::Transient);
        }
        CompactionError::NotCompactable { .. }
        | CompactionError::OverflowConvergenceFailed { .. }
        | CompactionError::IncompatibleNativeState { .. } => {
            guard.record_failure(CompactionFailureClass::SizeOrSchema);
        }
        CompactionError::Suppressed { .. }
        | CompactionError::RapidRefillThrashing { .. }
        | CompactionError::Cancelled
        | CompactionError::InvalidConfig { .. } => {}
    }
}

async fn sleep_with_cancel(
    dur: Duration,
    cancel: &CancellationToken,
) -> Result<(), CompactionError> {
    tokio::select! {
        () = cancel.cancelled() => Err(CompactionError::Cancelled),
        () = sleep(dur) => Ok(()),
    }
}

fn to_optional_token_count(tokens: u64) -> Option<TokenCount> {
    match u32::try_from(tokens) {
        Ok(v) => Some(TokenCount::new(v)),
        Err(err) => {
            tracing::warn!(
                tokens,
                error = %err,
                "pre_compaction_tokens exceeds u32 range, omitting optional TokenCount"
            );
            None
        }
    }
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
            let code_u16 = status.into_inner();
            let body_text = String::from_utf8_lossy(&body).into_owned();
            let kind = match code_u16 {
                401 => ModelErrorKind::Authentication,
                402 => ModelErrorKind::BillingOrQuota,
                403 => ModelErrorKind::PermissionDenied,
                404 => ModelErrorKind::ModelNotFound,
                413 => ModelErrorKind::ContextOverflow,
                429 => ModelErrorKind::RateLimited,
                503 | 529 => ModelErrorKind::Overloaded,
                500..=599 => ModelErrorKind::ServerError,
                _ => match error_code.as_deref() {
                    Some(ApiErrorCode::InvalidImage) => ModelErrorKind::ImageRejected,
                    Some(ApiErrorCode::ContextOverflow(_)) => ModelErrorKind::ContextOverflow,
                    _ if looks_like_context_overflow(&body_text) => ModelErrorKind::ContextOverflow,
                    _ => ModelErrorKind::BadRequest,
                },
            };
            CompactionError::Model(ModelError {
                kind,
                http_status: Some(status),
                provider_code: error_code.map(|c| c.as_str().to_owned()),
                retry_after_ms: retry_after_secs.map(|s| DurationMs::new(s.saturating_mul(1_000))),
                message: body_text,
            })
        }
        TransportError::StreamError {
            error_type,
            message,
            code,
            ..
        } => {
            let kind = match code.as_ref() {
                Some(ApiErrorCode::InvalidImage) => ModelErrorKind::ImageRejected,
                Some(ApiErrorCode::ContextOverflow(_)) => ModelErrorKind::ContextOverflow,
                _ if error_type == "rate_limit_error" => ModelErrorKind::RateLimited,
                _ if error_type == "overloaded_error" => ModelErrorKind::Overloaded,
                _ if looks_like_context_overflow(&message) => ModelErrorKind::ContextOverflow,
                _ => ModelErrorKind::ServerError,
            };
            CompactionError::Model(ModelError {
                kind,
                http_status: None,
                provider_code: code.map(|c| c.as_str().to_owned()),
                retry_after_ms: None,
                message,
            })
        }
        TransportError::ConnectTimeout { .. } | TransportError::IdleTimeout { .. } => {
            CompactionError::Model(ModelError {
                kind: ModelErrorKind::Timeout,
                http_status: None,
                provider_code: None,
                retry_after_ms: None,
                message: err.to_string(),
            })
        }
        TransportError::Connect { .. } => CompactionError::Model(ModelError {
            kind: ModelErrorKind::Network,
            http_status: None,
            provider_code: None,
            retry_after_ms: None,
            message: err.to_string(),
        }),
        TransportError::StreamBroken { .. }
        | TransportError::IncompleteStream { .. }
        | TransportError::MaxTokensTruncation => CompactionError::Model(ModelError {
            kind: ModelErrorKind::StreamIncomplete,
            http_status: None,
            provider_code: None,
            retry_after_ms: None,
            message: err.to_string(),
        }),
        TransportError::ProtocolDecode { .. } | TransportError::BufferOverflow { .. } => {
            CompactionError::Model(ModelError {
                kind: ModelErrorKind::ProtocolDecode,
                http_status: None,
                provider_code: None,
                retry_after_ms: None,
                message: err.to_string(),
            })
        }
        TransportError::Credential(_) => CompactionError::Model(ModelError {
            kind: ModelErrorKind::Authentication,
            http_status: None,
            provider_code: None,
            retry_after_ms: None,
            message: err.to_string(),
        }),
        TransportError::InvalidRequest { .. } => CompactionError::Model(ModelError {
            kind: ModelErrorKind::BadRequest,
            http_status: None,
            provider_code: None,
            retry_after_ms: None,
            message: err.to_string(),
        }),
        TransportError::DoomLoopAborted { .. }
        | TransportError::QueueFull { .. }
        | TransportError::EvictedFromQueue
        | TransportError::ActorClosed => CompactionError::Model(ModelError {
            kind: ModelErrorKind::ServerError,
            http_status: None,
            provider_code: None,
            retry_after_ms: None,
            message: err.to_string(),
        }),
    }
}

fn has_omitted_tool_placeholder(items: &[ConversationItem]) -> bool {
    items.iter().any(|item| match item {
        ConversationItem::ToolResult(tr) => tr.content.iter().any(|part| match part {
            ToolExecOutput::Text(t) => {
                let s = t.as_str();
                s.contains(HARD_CLEAR_TOOL_PLACEHOLDER) || s.contains(SOFT_TRIM_SEPARATOR)
            }
            _ => false,
        }),
        _ => false,
    })
}

fn looks_like_context_overflow(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("prompt is too long")
        || lower.contains("context_length_exceeded")
        || lower.contains("maximum context length")
        || lower.contains("too many tokens")
        || lower.contains("input is too long")
}
