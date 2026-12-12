//! 串行驱动会话。轮间决定下一份输入和配置，单轮只负责一次模型交互。

use std::collections::HashSet;
use std::error::Error;
use std::time::{Duration, Instant};

use aelita_compaction::util::token::estimate_items_tokens;
use aelita_compaction::{CompactionState, CompactionStrategy, CompactionTrigger};
use aelita_events::{
    AgentLoopFinished, AgentLoopStarted, AssistantPosition, Continuation, Event, LoopContinued,
    LoopOutcome, ModelError, ModelRequestRetrying, Observation, RecoveryReason, TurnFailure,
    TurnInterruptReason, emit_observation,
};
use aelita_hooks::{Hook, HookDecision, LoopEndParams, LoopStartParams};
use aelita_permission::{AutoReviewer, PermissionRequest, PermissionSession};
use aelita_sampler::{ResponseMode, SamplerMailAddr};
use aelita_tool_executor::ExecutionConfig;
use aelita_types::context::{Context, ConversationItem, InputSource, SyntheticReason, UserItem};
use aelita_types::id::{PromptId, RequestId, SessionId, Timestamp, TurnIndex};
use aelita_types::prompt::{Delivery, Prompt};
use aelita_types::protocol::{StopReason, Usage};
use tokio::sync::mpsc;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

use crate::compaction::{self, Plan, Status};
use crate::errors::model_failure;
use crate::prompt_queue::{self, Admission};
use crate::recovery::{self, Retries};
use crate::{
    LoopCommand, LoopConfig, LoopError, PromptQueue, Turn, TurnCompletion, TurnEnd, TurnTools,
    config, input, run_turn,
};

/// 跨调用保留的会话数据。调用方可用同一份状态再次进入循环。
pub struct LoopState {
    pub next_turn: TurnIndex,
    pub total_usage: Usage,
    pub context: Context,
    pub compaction: CompactionState,
    pub prompts: PromptQueue,
    pub injection_keys: HashSet<String>,
}

pub struct AgentLoop<'a, 'config> {
    pub session_id: SessionId,
    pub trigger_prompt_id: Option<PromptId>,
    pub state: &'a mut LoopState,
    pub config: &'a mut LoopConfig<'config>,
    pub commands: &'a mut mpsc::Receiver<LoopCommand<'config>>,
    pub hooks: &'a mut dyn Hook,
    pub observation: &'a Observation,
    pub cancel: &'a CancellationToken,
    pub now: fn() -> Timestamp,
    pub next_request_id: fn() -> RequestId,
    pub next_prompt_id: fn() -> PromptId,
}

/// 执行器每轮接管独占资源。宿主按生效配置提供这一批，权限会话跨轮借用。
pub struct LoopTools<'a, F> {
    pub execution: F,
    pub permission: &'a mut PermissionSession,
    pub approvals: Option<&'a mpsc::Sender<PermissionRequest>>,
    pub reviewer: Option<&'a dyn AutoReviewer>,
}

/// 结束原因由 AgentLoopFinished 一次交付。只有流程故障返回 Err。
pub async fn run_agent_loop<C, F>(
    sampler: &SamplerMailAddr,
    mut agent: AgentLoop<'_, '_>,
    strategy: &impl CompactionStrategy,
    mut tools: LoopTools<'_, F>,
) -> Result<(), LoopError>
where
    C: Send + 'static,
    F: FnMut(&LoopConfig<'_>, CancellationToken) -> ExecutionConfig<C>,
{
    let started = Instant::now();
    let start_turn = agent.state.next_turn;
    let initial_compactions = agent.state.compaction.compaction_count;
    emit_observation(
        agent.observation,
        Event::AgentLoopStarted(AgentLoopStarted {
            trigger_prompt_id: agent.trigger_prompt_id,
            start_turn,
        }),
    )
    .await?;

    let result = drive(sampler, &mut agent, strategy, &mut tools, start_turn).await;
    let turn_count = agent.state.next_turn.into_inner() - start_turn.into_inner();
    let total_usage = agent.state.total_usage;
    let duration_ms = started.elapsed().into();
    let error: Option<&(dyn Error + Send + Sync)> = match &result {
        Err(error) => Some(error),
        Ok(LoopOutcome::Failed(failure)) => Some(failure.as_ref()),
        Ok(_) => None,
    };
    agent
        .hooks
        .on_loop_end(LoopEndParams {
            session_id: agent.session_id,
            turn_count,
            total_usage,
            duration_ms,
            error,
            context_compacted: agent.state.compaction.compaction_count != initial_compactions,
            context: &agent.state.context,
        })
        .await;
    let (outcome, flow) = match result {
        Ok(outcome) => (outcome, Ok(())),
        Err(error) => {
            let failure = TurnFailure::Internal((&error).into());
            (LoopOutcome::Failed(Box::new(failure)), Err(error))
        }
    };
    emit_observation(
        agent.observation,
        Event::AgentLoopFinished(AgentLoopFinished {
            outcome,
            turn_count,
            total_usage,
            duration_ms,
        }),
    )
    .await?;
    flow
}

/// 待处理的输入、上轮结果及本次运行的续写预算均由当前调用持有。
async fn drive<C, F>(
    sampler: &SamplerMailAddr,
    agent: &mut AgentLoop<'_, '_>,
    strategy: &impl CompactionStrategy,
    tools: &mut LoopTools<'_, F>,
    start_turn: TurnIndex,
) -> Result<LoopOutcome, LoopError>
where
    C: Send + 'static,
    F: FnMut(&LoopConfig<'_>, CancellationToken) -> ExecutionConfig<C>,
{
    config::validate(agent.config)?;
    let initial = if agent.state.context.has_pending_history() {
        Next::PendingHistory
    } else {
        Next::Input(None)
    };
    let action = agent
        .hooks
        .on_loop_start(LoopStartParams {
            session_id: agent.session_id,
            start_turn,
            model_id: &agent.config.window.model_id,
            protocol: agent.config.window.protocol,
            context: &agent.state.context,
        })
        .await;
    let mut next = match input::handle(agent, action).await? {
        HookDecision::Proceed => initial,
        HookDecision::Abort(reason) => return Ok(LoopOutcome::HookStopped(reason)),
    };
    let mut pauses = 0;
    let mut lengths = 0;
    let mut retries = Retries::default();
    loop {
        let index = agent.state.next_turn;
        let count = index.into_inner() - start_turn.into_inner();
        let before_compactions = agent.state.compaction.compaction_count;
        let (raise_limit, unary) = match &next {
            Next::Resume(reason) => (*reason == Continuation::MaxTokens, false),
            Next::Retry(_, retry) => (
                retry.reason == RecoveryReason::ToolArgumentsTruncated,
                retry.reason == RecoveryReason::UnaryFallback,
            ),
            Next::PendingHistory | Next::Input(_) => (false, false),
        };
        let cost = match prepare(agent, strategy, next, count).await? {
            Boundary::Ready(cost) => cost,
            Boundary::End(end) => return Ok(end),
        };

        let next_index = index
            .into_inner()
            .checked_add(1)
            .ok_or(LoopError::TurnIndexExhausted)?;
        let request_id = (agent.next_request_id)();
        let turn = Turn {
            session_id: agent.session_id,
            index,
            request_id,
            started_at: (agent.now)(),
            total_usage: &mut agent.state.total_usage,
            compaction_usage: cost,
            context_compacted: agent.state.compaction.compaction_count != before_compactions,
            context: &mut agent.state.context,
            next_prompt_id: agent.next_prompt_id,
            injection_keys: &mut agent.state.injection_keys,
            hooks: agent.hooks,
            observation: agent.observation,
            cancel: agent.cancel,
        };
        let batch = TurnTools {
            execution: (tools.execution)(agent.config, agent.cancel.child_token()),
            permission: tools.permission,
            approvals: tools.approvals,
            reviewer: tools.reviewer,
        };
        // 续写最多放宽到宿主给出的模型上限，非流式回退只改变这一次请求。
        let mut request = agent.config.request.clone();
        let mut inference = *request.inference;
        if raise_limit {
            inference.max_tokens = agent.config.window.max_output_tokens;
        }
        if unary {
            request.options.response_mode = ResponseMode::UnaryBytes;
            inference.stream = false;
        }
        request.inference = &inference;
        let result = run_turn(sampler, turn, request, batch).await;
        agent.state.next_turn = TurnIndex::new(next_index);
        let result = result?;
        next = match (result.end, result.hook) {
            (TurnEnd::Finished(done), hook) => {
                retries = Retries::default();
                record_usage(agent, &done, result.usage.as_ref());
                match hook {
                    HookDecision::Abort(reason) => return Ok(LoopOutcome::HookStopped(reason)),
                    HookDecision::Proceed => {
                        let Some(next) =
                            continuation(agent, &done, request_id, &mut pauses, &mut lengths)
                        else {
                            return Ok(LoopOutcome::ModelStopped(done.stop_reason));
                        };
                        next
                    }
                }
            }
            (TurnEnd::Interrupted(_) | TurnEnd::ModelFailed(..), HookDecision::Abort(reason)) => {
                return Ok(LoopOutcome::HookStopped(reason));
            }
            (TurnEnd::Interrupted(reason), HookDecision::Proceed) => {
                return Ok(LoopOutcome::Interrupted(reason));
            }
            (TurnEnd::ModelFailed(error, reason), HookDecision::Proceed) => {
                let retry = match reason {
                    Some(RecoveryReason::ToolArgumentsTruncated) => {
                        let max_attempts = agent.config.limits.max_length_continuations;
                        if lengths >= max_attempts {
                            return Ok(LoopOutcome::ModelStopped(Some(StopReason::MaxTokens)));
                        }
                        lengths += 1;
                        Some(ModelRequestRetrying {
                            turn: index,
                            request_id,
                            reason: RecoveryReason::ToolArgumentsTruncated,
                            attempt: lengths,
                            max_attempts,
                            delay_ms: Duration::ZERO.into(),
                        })
                    }
                    Some(reason) => recovery::plan(
                        agent.config,
                        &mut retries,
                        &error,
                        reason,
                        index,
                        request_id,
                    ),
                    None => None,
                };
                let Some(retry) = retry else {
                    return Ok(LoopOutcome::Failed(
                        TurnFailure::Model(Box::new(error)).into(),
                    ));
                };
                Next::Retry(error, retry)
            }
        };
    }
}

/// 只有已完成的回答可以领取后续任务。工具、暂停和截断均有明确的续跑原因。
enum Next {
    PendingHistory,
    Input(Option<AssistantPosition>),
    Resume(Continuation),
    Retry(ModelError, ModelRequestRetrying),
}

enum Boundary {
    Ready(Option<Usage>),
    End(LoopOutcome),
}

/// 轮前排空命令，再领取输入和检查窗口。没有任务时不分配请求，也不消耗轮次。
async fn prepare(
    agent: &mut AgentLoop<'_, '_>,
    strategy: &impl CompactionStrategy,
    next: Next,
    count: u32,
) -> Result<Boundary, LoopError> {
    if agent.cancel.is_cancelled() {
        return Ok(Boundary::End(LoopOutcome::Interrupted(
            TurnInterruptReason::Cancelled,
        )));
    }
    let mut cost = None;
    let mut plan = None;
    agent.state.compaction.guard.on_turn_start();
    while let Ok(command) = agent.commands.try_recv() {
        match command {
            LoopCommand::Prompt(record) => {
                let event = prompt_queue::apply(&mut agent.state.prompts, record);
                emit_observation(agent.observation, event).await?;
            }
            LoopCommand::Configure(update) => {
                let Some(end) = config::configure(agent, strategy, *update, &mut cost).await?
                else {
                    continue;
                };
                return Ok(Boundary::End(end));
            }
            LoopCommand::ForceCompact(instructions) => {
                plan = Some(Plan {
                    trigger: CompactionTrigger::Manual,
                    instructions,
                });
            }
            LoopCommand::Interrupt(reason) => {
                return Ok(Boundary::End(LoopOutcome::Interrupted(reason)));
            }
        }
    }
    if agent
        .config
        .limits
        .max_turns
        .is_some_and(|limit| count >= limit.get())
    {
        let end = match next {
            Next::Input(position) if !agent.state.prompts.pending().any(|(_, held)| !held) => {
                LoopOutcome::Natural(position)
            }
            Next::Retry(error, _) => {
                LoopOutcome::Failed(TurnFailure::Model(Box::new(error)).into())
            }
            Next::PendingHistory | Next::Resume(_) | Next::Input(_) => LoopOutcome::MaxTurnsReached,
        };
        return Ok(Boundary::End(end));
    }

    let continuing = match &next {
        Next::Input(_) => false,
        Next::PendingHistory | Next::Resume(_) | Next::Retry(..) => true,
    };
    let admitted = match prompt_queue::deliver(agent, continuing).await? {
        Admission::Abort(reason) => return Ok(Boundary::End(LoopOutcome::HookStopped(reason))),
        Admission::Accepted => true,
        Admission::Blocked => false,
    };
    let reason = match &next {
        Next::Resume(Continuation::MaxTokens) => {
            append_continuation(agent).await?;
            Some(Continuation::MaxTokens)
        }
        Next::Resume(reason) => Some(*reason),
        Next::Input(_) if admitted && count > 0 => Some(Continuation::FollowUp),
        Next::Retry(error, retry) => {
            if retry.reason == RecoveryReason::ContextCompacted {
                plan = Some(Plan {
                    trigger: CompactionTrigger::ContextOverflow,
                    instructions: None,
                });
            }
            if !recovery::prepare(agent, error, retry.reason).await? {
                return Ok(Boundary::End(LoopOutcome::Failed(model_failure(error))));
            }
            None
        }
        Next::Input(_) | Next::PendingHistory => None,
    };
    if plan.is_none() && (admitted || continuing) {
        plan = compaction::automatic(agent, strategy);
    }
    let check_window = plan.is_some();
    let status = match plan {
        Some(plan) => compaction::compact(agent, strategy, plan, &mut cost, None).await?,
        None => Status::Skipped,
    };
    let completed = match status {
        Status::Stopped(end) => return Ok(Boundary::End(end)),
        Status::Skipped => false,
        Status::Completed => true,
    };
    let blocked = if check_window {
        compaction::blocked(agent, strategy)
    } else {
        None
    };
    match (next, blocked) {
        (Next::Input(position), _) if !admitted => {
            return Ok(Boundary::End(LoopOutcome::Natural(position)));
        }
        (Next::Retry(error, retry), blocked) => {
            let adjusted = retry.reason != RecoveryReason::ContextCompacted || completed;
            if !adjusted || blocked.is_some() {
                return Ok(Boundary::End(LoopOutcome::Failed(
                    TurnFailure::Model(Box::new(error)).into(),
                )));
            }
            let delay = Duration::from(retry.delay_ms);
            emit_observation(agent.observation, Event::ModelRequestRetrying(retry)).await?;
            if !delay.is_zero() {
                tokio::select! {
                    biased;
                    () = agent.cancel.cancelled() => return Ok(Boundary::End(LoopOutcome::Interrupted(TurnInterruptReason::Cancelled))),
                    () = sleep(delay) => return Ok(Boundary::Ready(cost)),
                }
            }
        }
        (Next::Input(_) | Next::Resume(_) | Next::PendingHistory, Some(end)) => {
            return Ok(Boundary::End(end));
        }
        (Next::Input(_) | Next::Resume(_) | Next::PendingHistory, None) => {
            let Some(reason) = reason else {
                return Ok(Boundary::Ready(cost));
            };
            let after_turn = TurnIndex::new(agent.state.next_turn.into_inner() - 1);
            emit_observation(
                agent.observation,
                Event::LoopContinued(LoopContinued { after_turn, reason }),
            )
            .await?;
        }
    }
    Ok(Boundary::Ready(cost))
}

fn continuation(
    agent: &AgentLoop<'_, '_>,
    done: &TurnCompletion,
    request_id: RequestId,
    pauses: &mut u32,
    lengths: &mut u32,
) -> Option<Next> {
    let limits = &agent.config.limits;
    if done.tool_count > 0
        && ![Some(StopReason::Refusal), Some(StopReason::ContentFilter)].contains(&done.stop_reason)
    {
        return Some(Next::Resume(Continuation::ToolResults));
    }
    match done.stop_reason {
        Some(StopReason::PauseTurn) if *pauses < limits.max_pause_continuations => {
            *pauses += 1;
            Some(Next::Resume(Continuation::PauseTurn))
        }
        Some(StopReason::MaxTokens)
            if *lengths < limits.max_length_continuations
                && !agent.config.length_continuation.is_empty() =>
        {
            *lengths += 1;
            Some(Next::Resume(Continuation::MaxTokens))
        }
        Some(StopReason::EndTurn) | None if done.complete => {
            *pauses = 0;
            *lengths = 0;
            Some(Next::Input(final_position(
                &agent.state.context,
                done,
                request_id,
            )))
        }
        Some(
            StopReason::ToolUse
            | StopReason::Refusal
            | StopReason::ContentFilter
            | StopReason::MaxTokens
            | StopReason::PauseTurn
            | StopReason::EndTurn,
        )
        | None => None,
    }
}

/// 主请求的用量覆盖已返回的助手消息，刚执行的工具结果要到下一轮才会被采样。
fn record_usage(agent: &mut AgentLoop<'_, '_>, done: &TurnCompletion, usage: Option<&Usage>) {
    let covered = done.assistant_range.end;
    let state = &mut agent.state.compaction;
    let bpt = agent.config.window.effective_bytes_per_token();
    let total = state.estimate_tokens_cached(&agent.state.context, bpt);
    let tail = agent.state.context.conversations().split_at(covered).1;
    let estimate = total.saturating_sub(estimate_items_tokens(tail, bpt));
    state.tracker.mark_sampled(covered);
    state.on_model_response_ok(usage, covered, estimate, true);
    state.rapid_refill.on_turn_completed();
}

async fn append_continuation(agent: &mut AgentLoop<'_, '_>) -> Result<(), LoopError> {
    let prompt = Prompt::system_injection(
        (agent.next_prompt_id)(),
        (agent.now)(),
        Delivery::Steering,
        agent.config.length_continuation.to_vec(),
    );
    let item = UserItem::synthetic(prompt, SyntheticReason::LengthContinue, InputSource::Engine);
    input::append(
        &mut agent.state.context,
        agent.observation,
        agent.state.next_turn,
        item,
        None,
    )
    .await
}

fn final_position(
    context: &Context,
    done: &TurnCompletion,
    request_id: RequestId,
) -> Option<AssistantPosition> {
    let messages = context.conversations().get(done.assistant_range.clone())?;
    messages
        .iter()
        .enumerate()
        .rev()
        .find_map(|(message_index, item)| {
            let ConversationItem::Assistant(message) = item else {
                return None;
            };
            if message
                .phase
                .as_ref()
                .is_some_and(|phase| phase.is_nonterminal())
                || message.text_content().trim().is_empty()
            {
                return None;
            }
            Some(AssistantPosition {
                request_id,
                message_index,
            })
        })
}
