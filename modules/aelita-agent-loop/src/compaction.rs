//! 在下一次采样前评估窗口，压缩请求沿用当前模型的路由和传输参数。

use std::time::Instant;

use aelita_compaction::{
    CompactionError, CompactionOutcome, CompactionRequest, CompactionStrategy, CompactionTransport,
    CompactionTrigger, WindowLevel,
};
use aelita_events::{
    CompactionCompleted, CompactionEnded, CompactionResult, CompactionStarted, Event, LoopOutcome,
    ModelError, TurnFailure, TurnInterruptReason, emit_observation,
};
use aelita_hooks::{AfterCompactParams, BeforeCompactAction, BeforeCompactParams, HookDecision};
use aelita_sampler::{CanonicalErrorKind, TransportError};
use aelita_types::context::{Context, ConversationItem};
use aelita_types::id::TokenCount;
use aelita_types::protocol::{StopReason, Usage};

use crate::{AgentLoop, LoopConfig, LoopError, errors::model_failure, input};

pub(crate) enum Status {
    Completed,
    Skipped,
    Stopped(LoopOutcome),
}

/// 显式请求优先于水位触发，同一轮只发起一次常规压缩。
pub(crate) struct Plan {
    pub trigger: CompactionTrigger,
    pub instructions: Option<String>,
}

pub(crate) fn automatic(
    agent: &AgentLoop<'_, '_>,
    strategy: &impl CompactionStrategy,
) -> Option<Plan> {
    let window = strategy.evaluate(
        &agent.state.context,
        &agent.state.compaction,
        &agent.config.window,
    );
    match window.level {
        WindowLevel::Compact | WindowLevel::Blocked => Some(Plan {
            trigger: CompactionTrigger::ThresholdReached,
            instructions: None,
        }),
        WindowLevel::Ok | WindowLevel::Warn | WindowLevel::Prefire => None,
    }
}

/// 一次压缩只触发一对起止事件。切换模型时，旧端点生成摘要失败后可以改用目标端点。
pub(crate) async fn compact(
    agent: &mut AgentLoop<'_, '_>,
    strategy: &impl CompactionStrategy,
    plan: Plan,
    cost: &mut Option<Usage>,
    switch_to: Option<&LoopConfig<'_>>,
) -> Result<Status, LoopError> {
    let started = Instant::now();
    let turn = Some(agent.state.next_turn);
    let trigger = plan.trigger;
    emit_observation(
        agent.observation,
        Event::CompactionStarted(CompactionStarted { turn, trigger }),
    )
    .await?;
    let before = strategy.evaluate(
        &agent.state.context,
        &agent.state.compaction,
        &agent.config.window,
    );
    let action = agent
        .hooks
        .before_compact(BeforeCompactParams {
            session_id: agent.session_id,
            turn,
            tokens_before: tokens(before.active_tokens),
            custom_instructions: plan.instructions.as_deref(),
            context: &agent.state.context,
        })
        .await;
    let instructions = match action {
        BeforeCompactAction::Proceed => plan.instructions,
        BeforeCompactAction::WithInstructions(text) => Some(text),
        BeforeCompactAction::Skip => {
            end(agent, started, CompactionResult::Skipped).await?;
            return Ok(Status::Skipped);
        }
        BeforeCompactAction::Abort(reason) => {
            end(
                agent,
                started,
                CompactionResult::HookAborted(reason.clone()),
            )
            .await?;
            return Ok(Status::Stopped(LoopOutcome::HookStopped(reason)));
        }
    };

    let plan = Plan {
        trigger,
        instructions,
    };
    let hard =
        trigger == CompactionTrigger::ContextOverflow || before.level == WindowLevel::Blocked;
    let mut spent = Usage::default();
    let mut result = attempt(agent, strategy, &plan, None, hard, &mut spent).await;
    if switch_to.is_some() && result.as_ref().is_err_and(can_fallback) {
        result = attempt(agent, strategy, &plan, switch_to, hard, &mut spent).await;
    }
    agent.state.total_usage += spent;
    *cost = Some(cost.unwrap_or_default() + spent);
    let outcome = match result {
        Ok(outcome) => outcome,
        Err(error) => return failure(agent, started, trigger, error).await,
    };
    let action = agent
        .hooks
        .after_compact(AfterCompactParams {
            session_id: agent.session_id,
            turn,
            tokens_before: tokens(outcome.before_tokens),
            tokens_after: tokens(outcome.after_tokens),
            compacted_items: count(outcome.replaced_items.len()),
            summary: outcome.summary.as_ref(),
            context: &agent.state.context,
        })
        .await;
    let mut completed = CompactionCompleted::from(&outcome);
    completed.usage = spent;
    end(agent, started, CompactionResult::Completed(completed)).await?;
    match input::handle(agent, action).await? {
        HookDecision::Proceed
            if trigger == CompactionTrigger::ContextOverflow
                && outcome.after_tokens >= outcome.before_tokens =>
        {
            Ok(Status::Skipped)
        }
        HookDecision::Proceed => Ok(Status::Completed),
        HookDecision::Abort(reason) => Ok(Status::Stopped(LoopOutcome::HookStopped(reason))),
    }
}

fn tokens(value: u64) -> TokenCount {
    TokenCount::new(u32::try_from(value).unwrap_or(u32::MAX))
}

fn count(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

async fn end(
    agent: &mut AgentLoop<'_, '_>,
    started: Instant,
    result: CompactionResult,
) -> Result<(), LoopError> {
    emit_observation(
        agent.observation,
        Event::CompactionEnded(CompactionEnded {
            turn: Some(agent.state.next_turn),
            result,
            duration_ms: started.elapsed().into(),
        }),
    )
    .await?;
    Ok(())
}

/// 只压缩已消费的历史。待回答的问题和待消费的工具结果连同对应调用一起保留。
fn history_end(context: &Context, sampled: usize) -> usize {
    let items = context.conversations();
    let mut end = items.len();
    while end > sampled {
        let Some(
            ConversationItem::User(_)
            | ConversationItem::ToolResult(_)
            | ConversationItem::MessagesPause(_),
        ) = items.get(end - 1)
        else {
            break;
        };
        end -= 1;
    }
    let Some(ConversationItem::ToolResult(_)) = items.get(end) else {
        return end;
    };
    while end > 0 {
        let Some(ConversationItem::Assistant(assistant)) = items.get(end - 1) else {
            break;
        };
        if assistant.tool_uses().next().is_none() {
            break;
        }
        end -= 1;
    }
    end
}

/// 策略负责原生压缩、摘要降载和熔断。硬窗口下摘要仍失败，才使用本地确定性截断。
async fn attempt(
    agent: &mut AgentLoop<'_, '_>,
    strategy: &impl CompactionStrategy,
    plan: &Plan,
    target: Option<&LoopConfig<'_>>,
    hard: bool,
    spent: &mut Usage,
) -> Result<CompactionOutcome, CompactionError> {
    let config = target.unwrap_or(agent.config);
    let state = &mut agent.state.compaction;
    let context = &mut agent.state.context;
    let end = history_end(context, state.tracker.sampled_through_len);
    if end == 0 {
        return Err(CompactionError::NotCompactable("尚无已消费的历史"));
    }
    let request = &config.request;
    let transport = CompactionTransport {
        request_path: Some(request.path.clone()),
        extra_headers: request.headers.clone(),
        sampler_options: request.options.clone(),
        reasoning: request.inference.reasoning,
        prompt_cache_key: request.inference.prompt_cache_key.map(str::to_owned),
    };
    let now = (agent.now)();
    let build = || CompactionRequest {
        trigger: plan.trigger,
        model: &config.window,
        endpoint: &request.endpoint,
        system_prompt: request.inference.system,
        tools: config.compaction_tools,
        transport: &transport,
        custom_instructions: plan.instructions.as_deref(),
        carryover: config.carryover,
        reconstruction: config.reconstruction,
        now,
        cancel: agent.cancel.child_token(),
        require_portable_summary: plan.trigger == CompactionTrigger::ModelSwitch,
    };
    // 有未消费的尾部时，先在历史前缀上生成摘要。失败、取消都不改变原会话。
    let mut prefix = (end < context.len())
        .then(|| Context::from_conversations(context.conversations().split_at(end).0.to_vec()));
    let source = prefix.as_mut().unwrap_or(context);
    let mut usage = Usage::default();
    let result = strategy.compact(source, state, build(), &mut usage).await;
    *spent += usage;
    let outcome = match result {
        Err(error) if hard && plan.trigger.is_auto() && can_fallback(&error) => {
            strategy.deterministic_truncate(source, state, &build())?
        }
        result => result?,
    };
    let Some(mut prefix) = prefix else {
        return Ok(outcome);
    };
    prefix.extend(context.conversations().split_at(end).1.iter().cloned());
    *context = prefix;
    Ok(outcome)
}

fn can_fallback(error: &CompactionError) -> bool {
    match error {
        CompactionError::Sampler(error) => {
            error.is_retryable() || error.canonical_kind() == CanonicalErrorKind::ContextLength
        }
        CompactionError::Timeout
        | CompactionError::IncompleteResponse
        | CompactionError::OutputLimit
        | CompactionError::InvalidSummary(_) => true,
        CompactionError::UnexpectedStop(reason) => {
            ![StopReason::Refusal, StopReason::ContentFilter].contains(reason)
        }
        CompactionError::Cancelled
        | CompactionError::Suppressed(_)
        | CompactionError::RapidRefillThrashing(_)
        | CompactionError::OverflowConvergenceFailed(_)
        | CompactionError::NotCompactable(_)
        | CompactionError::IncompatibleNativeState(_)
        | CompactionError::InvalidConfig(_)
        | CompactionError::Serialization(_)
        | CompactionError::Fingerprint(_) => false,
    }
}

fn summary(kind: CanonicalErrorKind, message: String) -> ModelError {
    ModelError {
        kind,
        message,
        http_status: None,
        provider_code: None,
        retryable: false,
        retry_after_ms: None,
    }
}

/// 水位压缩允许原历史继续采样，物理窗口已满时不得发出明知装不下的请求。
pub(crate) fn blocked(
    agent: &AgentLoop<'_, '_>,
    strategy: &impl CompactionStrategy,
) -> Option<LoopOutcome> {
    let window = strategy.evaluate(
        &agent.state.context,
        &agent.state.compaction,
        &agent.config.window,
    );
    if window.level != WindowLevel::Blocked {
        return None;
    }
    let error = summary(
        CanonicalErrorKind::ContextLength,
        format!(
            "上下文估算 {} tokens，已达到阻塞阈值 {} tokens",
            window.active_tokens, window.blocking_threshold
        ),
    );
    Some(LoopOutcome::Failed(
        TurnFailure::Model(Box::new(error)).into(),
    ))
}

/// 摘要模型失败归入业务结果。通道、配置、序列化故障才向调用方返回流程错误。
async fn failure(
    agent: &mut AgentLoop<'_, '_>,
    started: Instant,
    trigger: CompactionTrigger,
    error: CompactionError,
) -> Result<Status, LoopError> {
    let recoverable = can_fallback(&error);
    let model = match error {
        CompactionError::Cancelled => {
            end(agent, started, CompactionResult::Cancelled).await?;
            return Ok(Status::Stopped(LoopOutcome::Interrupted(
                TurnInterruptReason::Cancelled,
            )));
        }
        CompactionError::Sampler(error) => match *error {
            error @ (TransportError::ActorClosed
            | TransportError::QueueFull { .. }
            | TransportError::EvictedFromQueue) => Err(LoopError::Sampler(error)),
            error => Ok(ModelError::from(&error)),
        },
        CompactionError::Serialization(error) => Err(LoopError::from(error)),
        CompactionError::Fingerprint(_)
        | CompactionError::InvalidConfig(_)
        | CompactionError::IncompatibleNativeState(_) => Err(LoopError::from(error)),
        CompactionError::Suppressed(_) | CompactionError::RapidRefillThrashing(_) => {
            end(agent, started, CompactionResult::Skipped).await?;
            return Ok(Status::Skipped);
        }
        CompactionError::NotCompactable(_) | CompactionError::OverflowConvergenceFailed(_) => {
            let reason = summary(CanonicalErrorKind::ContextLength, error.to_string());
            end(
                agent,
                started,
                CompactionResult::Failed(TurnFailure::Model(Box::new(reason)).into()),
            )
            .await?;
            return Ok(Status::Skipped);
        }
        CompactionError::UnexpectedStop(StopReason::ContentFilter | StopReason::Refusal) => Ok(
            summary(CanonicalErrorKind::ContentPolicy, error.to_string()),
        ),
        CompactionError::Timeout
        | CompactionError::IncompleteResponse
        | CompactionError::UnexpectedStop(_)
        | CompactionError::OutputLimit
        | CompactionError::InvalidSummary(_) => {
            Ok(summary(CanonicalErrorKind::StreamError, error.to_string()))
        }
    };
    let model = match model {
        Ok(model) => model,
        Err(error) => {
            end(
                agent,
                started,
                CompactionResult::Failed(Box::new(TurnFailure::Internal((&error).into()))),
            )
            .await?;
            return Err(error);
        }
    };
    end(
        agent,
        started,
        CompactionResult::Failed(model_failure(&model)),
    )
    .await?;
    if trigger == CompactionTrigger::ModelSwitch || recoverable {
        return Ok(Status::Skipped);
    }
    Ok(Status::Stopped(LoopOutcome::Failed(
        TurnFailure::Model(Box::new(model)).into(),
    )))
}
