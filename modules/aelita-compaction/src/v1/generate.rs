//! 先尝试模型明确支持的原生压缩，再按输入预算生成可迁移摘要。

use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::time::sleep;

use aelita_protocol_serialization::{
    InferenceConfig, ReasoningConfig, RequestMode, ToolsConfig,
    anthropic_types::types::content::ContentBlock as AnthropicBlock,
    openai_responses_types::compaction::CompactItem,
};
use aelita_sampler::{CanonicalErrorKind, CompletedMessage, TransportError};
use aelita_types::basic_types::{ContentBlock, ToolExecOutput};
use aelita_types::context::{
    CompactionItem, CompactionOrigin, CompactionPayload, Context, ConversationItem,
    NativeCompaction,
};
use aelita_types::id::{CompactionSummaryText, MaxOutputTokens, Timestamp, TokenCount};
use aelita_types::protocol::{ApiProtocol, StopReason};

use super::config::{LadderStage, V1Config};
use super::ladder::{prepare_fitted_input, prepare_lossy_input, prepare_verbatim_input};
use super::prefire::GeneratedCompaction;
use super::prompt::{V1SummaryPromptOptions, build_v1_summary_prompt};
use super::sample::Sampling;
use crate::images::strip_failed_images;
use crate::util::projection::{HARD_CLEAR_TOOL_PLACEHOLDER, SOFT_TRIM_SEPARATOR};
use crate::util::summary::{clean_compaction_summary, neutralize_boundary_tags};
use crate::util::token::{estimate_items_tokens, estimate_text_tokens};
use crate::util::truncation::build_deterministic_fallback_summary;
use crate::{
    CompactionError, CompactionKind, CompactionRequest, CompactionTrigger,
    NativeCompactionCapability,
};

const RETRY_DELAY: Duration = Duration::from_secs(3);

fn token_count(tokens: u64) -> Option<TokenCount> {
    match u32::try_from(tokens) {
        Ok(value) => Some(TokenCount::new(value)),
        Err(error) => {
            tracing::warn!(%error, tokens, "压缩前估算超过可记录范围");
            None
        }
    }
}

pub(super) fn deterministic(
    items: &[ConversationItem],
    request: &CompactionRequest<'_>,
    before: u64,
) -> Result<GeneratedCompaction, CompactionError> {
    if items.iter().any(|item| {
        let ConversationItem::Compaction(checkpoint) = item else {
            return false;
        };
        checkpoint.summary.is_none() && checkpoint.native.is_some()
    }) {
        return Err(CompactionError::NotCompactable(
            "确定性截断无法恢复原生密文中的历史",
        ));
    }
    let window = u64::from(request.model.context_window.into_inner());
    let bpt = request.model.effective_bytes_per_token();
    let cap = (window / 4).saturating_mul(bpt).min(400_000);
    let bytes = (window / 50).saturating_mul(bpt).max(20_000).min(cap);
    let text = build_deterministic_fallback_summary(items, bytes as usize);
    summary_item(text, CompactionKind::Truncation, request.now, before)
}

fn summary_item(
    text: String,
    kind: CompactionKind,
    now: Timestamp,
    before: u64,
) -> Result<GeneratedCompaction, CompactionError> {
    let summary = CompactionSummaryText::try_new(Arc::<str>::from(text)).map_err(|error| {
        tracing::debug!(%error, "摘要校验失败");
        CompactionError::InvalidSummary("摘要为空")
    })?;
    Ok(GeneratedCompaction {
        kind,
        item: CompactionItem::summary(summary, Some(now), token_count(before)),
    })
}

pub(super) async fn generate(
    sampling: &mut Sampling<'_>,
    items: &[ConversationItem],
    before: u64,
    config: &V1Config,
    capability: &mut NativeCompactionCapability,
) -> Result<GeneratedCompaction, CompactionError> {
    let request = sampling.request;
    // 原生协议不传自定义摘要指令。切换模型或有额外指令时直接生成便携摘要。
    if !request.require_portable_summary
        && request.trigger != CompactionTrigger::ModelSwitch
        && request
            .custom_instructions
            .is_none_or(|s| s.trim().is_empty())
    {
        let modes: &[RequestMode<'_>] = match *capability {
            NativeCompactionCapability::None => &[],
            NativeCompactionCapability::ResponsesTrigger => {
                &[RequestMode::CompactTrigger, RequestMode::Compact]
            }
            NativeCompactionCapability::ResponsesEndpoint
            | NativeCompactionCapability::AnthropicMessages => &[RequestMode::Compact],
        };
        for &mode in modes {
            let mut inference =
                InferenceConfig::new(&request.model.model_id, request.model.max_output_tokens);
            let endpoint_compact = match mode {
                RequestMode::Compact => request.model.protocol == ApiProtocol::OpenAiResponses,
                RequestMode::CompactTrigger | RequestMode::Standard | RequestMode::WebSocket(_) => {
                    false
                }
            };
            if !endpoint_compact {
                inference.tools = request
                    .tools
                    .filter(|t| t.defs.tool_len() > 0)
                    .map(|t| ToolsConfig::from_custom(t.defs.as_ref()));
            }
            let body = sampling.serialize(items, inference, mode)?;
            match sampling.send(body, mode).await {
                Ok(message) => {
                    let Some(native) = native_item(message, request, mode, before)? else {
                        continue;
                    };
                    return Ok(native);
                }
                Err(CompactionError::Sampler(error))
                    if [
                        CanonicalErrorKind::BadRequest,
                        CanonicalErrorKind::NotFound,
                        CanonicalErrorKind::ContextLength,
                    ]
                    .contains(&error.canonical_kind()) =>
                {
                    // 只有端点不存在或服务端明确拒绝压缩参数时，才记住降级路由。
                    // 图片、工具、内容或窗口引起的失败只影响当前请求。
                    if unsupported_route(&error) {
                        *capability = match mode {
                            RequestMode::CompactTrigger => {
                                NativeCompactionCapability::ResponsesEndpoint
                            }
                            RequestMode::Compact => NativeCompactionCapability::None,
                            RequestMode::Standard | RequestMode::WebSocket(_) => *capability,
                        };
                    }
                    tracing::debug!(kind = ?error.canonical_kind(), "原生压缩不可用，尝试下一条压缩路径");
                }
                Err(CompactionError::OutputLimit) => {
                    tracing::debug!("原生压缩返回被截断，尝试下一条压缩路径");
                }
                Err(error) => return Err(error),
            }
        }
    }
    local_summary(sampling, items, before, config).await
}

fn unsupported_route(error: &TransportError) -> bool {
    let TransportError::HttpStatus { status, body, .. } = error else {
        return false;
    };
    if status.into_inner() == 404 {
        return true;
    }
    if status.into_inner() != 400 {
        return false;
    }
    let body = String::from_utf8_lossy(body).to_ascii_lowercase();
    body.contains("compact")
        && [
            "unsupported",
            "not supported",
            "unknown parameter",
            "unrecognized",
            "not allowed",
        ]
        .iter()
        .any(|keyword| body.contains(keyword))
}

fn native_item(
    message: CompletedMessage,
    request: &CompactionRequest<'_>,
    mode: RequestMode<'_>,
    before: u64,
) -> Result<Option<GeneratedCompaction>, CompactionError> {
    if message.stop_reason != Some(StopReason::EndTurn) {
        return Ok(None);
    }
    let model = request.model;
    let mut messages = message.messages.into_iter();
    let Some(assistant) = messages.next() else {
        return Ok(None);
    };
    if messages.next().is_some() {
        return Ok(None);
    }
    let timestamp = Some(request.now);
    let tokens = token_count(before);
    if model.protocol == ApiProtocol::AnthropicMessages {
        let Some([AnthropicBlock::Compaction(block)]) = assistant.messages_content.as_deref()
        else {
            return Ok(None);
        };
        let origin = CompactionOrigin::new(
            model.protocol,
            model.endpoint_url.clone(),
            model.model_id.clone(),
        );
        let Some(text) = block
            .content
            .as_deref()
            .filter(|text| !text.trim().is_empty())
        else {
            if block
                .encrypted_content
                .as_deref()
                .is_none_or(|value| value.trim().is_empty())
            {
                return Ok(None);
            }
            return Ok(Some(GeneratedCompaction {
                kind: CompactionKind::NativeAnthropic,
                item: CompactionItem::native(
                    NativeCompaction::anthropic(origin, block.clone()),
                    timestamp,
                    tokens,
                ),
            }));
        };
        let summary = CompactionSummaryText::try_new(Arc::<str>::from(
            neutralize_boundary_tags(text).as_ref(),
        ))
        .map_err(|error| {
            tracing::debug!(%error, "原生摘要校验失败");
            CompactionError::InvalidSummary("原生摘要为空")
        })?;
        // 签名对应原始正文，只对另存的便携文本做标签中和。
        let native = NativeCompaction::anthropic(origin, block.clone());
        return Ok(Some(GeneratedCompaction {
            kind: CompactionKind::NativeAnthropic,
            item: CompactionItem::native_with_summary(native, summary, timestamp, tokens),
        }));
    }
    let mut blocks = assistant.content.into_iter();
    let Some(ContentBlock::Compaction(native)) = blocks.next() else {
        return Ok(None);
    };
    if blocks.next().is_some()
        || !native
            .origin
            .matches_endpoint(model.protocol, &model.endpoint_url)
    {
        return Ok(None);
    }
    // Trigger 只允许一个有效密文项。独立端点由采样器校验并保留完整回放窗口。
    match mode {
        RequestMode::CompactTrigger => {
            let CompactionPayload::Responses { output } = &native.payload else {
                return Ok(None);
            };
            let [
                CompactItem::Compaction {
                    encrypted_content, ..
                },
            ] = output.as_slice()
            else {
                return Ok(None);
            };
            if encrypted_content.trim().is_empty() {
                return Ok(None);
            }
        }
        RequestMode::Compact => { /* 独立端点已经校验了完整回放窗口。 */ }
        RequestMode::Standard | RequestMode::WebSocket(_) => return Ok(None),
    }
    Ok(Some(GeneratedCompaction {
        kind: CompactionKind::NativeResponses,
        item: CompactionItem::native(*native, timestamp, tokens),
    }))
}

async fn local_summary(
    sampling: &mut Sampling<'_>,
    items: &[ConversationItem],
    before: u64,
    config: &V1Config,
) -> Result<GeneratedCompaction, CompactionError> {
    let request = sampling.request;
    let model = request.model;
    let window = u64::from(model.context_window.into_inner());
    let bpt = model.effective_bytes_per_token();
    let reserve =
        u64::from(model.max_output_tokens.into_inner()).min(config.summary_reserve_tokens);
    let prior = items.iter().any(ConversationItem::is_compaction);
    let omitted = items.iter().any(|item| {
        let ConversationItem::ToolResult(result) = item else {
            return false;
        };
        result.content.iter().any(|part| {
            let ToolExecOutput::Text(text) = part else {
                return false;
            };
            text.as_str().contains(HARD_CLEAR_TOOL_PLACEHOLDER)
                || text.as_str().contains(SOFT_TRIM_SEPARATOR)
        })
    });
    let mut rejected_cost = None;
    for stage in [
        LadderStage::Verbatim,
        LadderStage::VerbatimFitted,
        LadderStage::Lossy,
    ] {
        if request.cancel.is_cancelled() {
            return Err(CompactionError::Cancelled);
        }
        let tools = request
            .tools
            .filter(|t| stage != LadderStage::Lossy && t.defs.tool_len() > 0);
        let budget = window
            .saturating_sub(reserve)
            .saturating_sub(request.fixed_input_tokens(tools.is_some()));
        // 服务端的实际窗口可能小于本地估算。再次拟合时必须减少输入。
        let budget =
            rejected_cost.map_or(budget, |cost: u64| budget.min(cost.saturating_mul(7) / 10));
        let budget = if stage == LadderStage::Lossy {
            budget.min(window * 7 / 10)
        } else {
            budget
        };
        let prompt = build_v1_summary_prompt(V1SummaryPromptOptions {
            has_tools: tools.is_some(),
            has_prior_summary: prior,
            has_reconstruction: request.reconstruction.is_some_and(|s| !s.is_empty()),
            has_omitted_content: omitted || stage != LadderStage::Verbatim,
            custom_instructions: request.custom_instructions,
        });
        let prompt_cost = estimate_text_tokens(&prompt, bpt);
        if reserve == 0 || budget <= prompt_cost {
            continue;
        }
        let Some(mut input) = (match stage {
            LadderStage::Verbatim if before.saturating_add(prompt_cost) > budget => continue,
            LadderStage::Verbatim => Some(prepare_verbatim_input(
                items,
                model.protocol,
                &prompt,
                request.now,
            )),
            LadderStage::VerbatimFitted => {
                prepare_fitted_input(items, model.protocol, budget, bpt, &prompt, request.now)
            }
            LadderStage::Lossy => prepare_lossy_input(items, budget, bpt, &prompt, request.now),
        }) else {
            continue;
        };
        let cost = estimate_items_tokens(input.conversations(), bpt);
        if input.len() < 2 || cost > budget {
            continue;
        }
        let max_tokens = MaxOutputTokens::try_new(reserve as u32)
            .map_err(|error| CompactionError::InvalidConfig(error.to_string()))?;
        let mut inference = InferenceConfig::new(&model.model_id, max_tokens);
        inference.reasoning = request.transport.reasoning;
        inference.tools = tools.map(|t| ToolsConfig::from_custom(t.defs.as_ref()));
        match sample_summary(sampling, &mut input, inference, config).await {
            Ok(text) => return summary_item(text, CompactionKind::Summary, request.now, before),
            Err(CompactionError::Sampler(error))
                if error.canonical_kind() == CanonicalErrorKind::ContextLength =>
            {
                rejected_cost = Some(cost);
            }
            Err(CompactionError::InvalidSummary(_)) if tools.is_some() => continue,
            Err(CompactionError::OutputLimit | CompactionError::InvalidSummary(_)) => break,
            Err(error) => return Err(error),
        }
    }
    deterministic(items, request, before)
}

async fn sample_summary(
    sampling: &mut Sampling<'_>,
    input: &mut Context,
    mut inference: InferenceConfig<'_>,
    config: &V1Config,
) -> Result<String, CompactionError> {
    let mut body = sampling.serialize(input.conversations(), inference, RequestMode::Standard)?;
    for attempt in 1..=config.max_summary_attempts {
        let retry = attempt < config.max_summary_attempts;
        let message = match sampling.send(body.clone(), RequestMode::Standard).await {
            Ok(message) => message,
            Err(CompactionError::OutputLimit)
                if retry
                    && inference.reasoning.is_some()
                    && inference.reasoning != Some(ReasoningConfig::Disabled) =>
            {
                inference.reasoning = Some(ReasoningConfig::Disabled);
                body =
                    sampling.serialize(input.conversations(), inference, RequestMode::Standard)?;
                continue;
            }
            Err(CompactionError::Sampler(error)) if retry => {
                if strip_failed_images(input, &error) {
                    body = sampling.serialize(
                        input.conversations(),
                        inference,
                        RequestMode::Standard,
                    )?;
                    continue;
                }
                if !error.is_retryable()
                    || error.canonical_kind() == CanonicalErrorKind::QuotaOrBalance
                {
                    return Err(CompactionError::Sampler(error));
                }
                wait_retry(sampling, error.retry_after().unwrap_or(RETRY_DELAY)).await?;
                continue;
            }
            Err(error) => return Err(error),
        };
        let reason = message
            .stop_reason
            .ok_or(CompactionError::IncompleteResponse)?;
        if reason != StopReason::EndTurn {
            return Err(CompactionError::UnexpectedStop(reason));
        }
        if message
            .messages
            .iter()
            .any(|assistant| assistant.has_tool_uses() || assistant.refusals().next().is_some())
        {
            return Err(CompactionError::InvalidSummary("摘要包含工具调用或拒答"));
        }
        let text: String = message
            .messages
            .iter()
            .map(|message| message.text_content())
            .collect();
        match clean_compaction_summary(&text, config.min_summary_chars) {
            Ok(cleaned) => return Ok(cleaned.text),
            Err(error) if retry => {
                tracing::debug!(%error, attempt, "重试无效摘要");
                wait_retry(sampling, RETRY_DELAY).await?;
            }
            Err(error) => return Err(error),
        }
    }
    Err(CompactionError::InvalidSummary("摘要重试次数耗尽"))
}

async fn wait_retry(sampling: &Sampling<'_>, delay: Duration) -> Result<(), CompactionError> {
    if sampling
        .deadline
        .is_some_and(|end| delay >= end.saturating_duration_since(Instant::now()))
    {
        return Err(CompactionError::Timeout);
    }
    tokio::select! {
        () = sampling.request.cancel.cancelled() => Err(CompactionError::Cancelled),
        () = sleep(delay) => Ok(()),
    }
}
