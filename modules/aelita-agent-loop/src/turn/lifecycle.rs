//! 单轮开始前的上下文注入，以及返回前的 Hook 和轮次事件。

use aelita_events::{Event, TurnEnded, TurnFailure, TurnOutcome, emit_observation};
use aelita_hooks::{HookDecision, TurnEndParams, TurnErrorParams, TurnStartParams};
use aelita_types::id::{DurationMs, ModelId};
use aelita_types::protocol::{ApiProtocol, Usage};

use super::{Turn, TurnEnd, TurnResult};
use crate::{LoopError, errors::model_failure, input};

/// 在序列化之前应用本轮注入。去重集合和提示标识均由宿主提供。
pub(super) async fn start(
    turn: &mut Turn<'_>,
    model_id: &ModelId,
    protocol: ApiProtocol,
) -> Result<HookDecision, LoopError> {
    let action = turn
        .hooks
        .on_turn_start(TurnStartParams {
            session_id: turn.session_id,
            turn: turn.index,
            model_id,
            protocol,
            context: turn.context,
        })
        .await;
    input::apply(
        action,
        turn.context,
        turn.injection_keys,
        turn.observation,
        turn.index,
        turn.next_prompt_id,
        turn.started_at,
    )
    .await
}

/// 模型失败通知错误 Hook，流程故障保留原始错误交给调用方。
pub(super) async fn finish(
    turn: Turn<'_>,
    result: Result<TurnEnd, LoopError>,
    usage: Option<Usage>,
    mut hook: HookDecision,
    duration_ms: DurationMs,
) -> Result<TurnResult, LoopError> {
    // 先入账，之后的工具回收或事件发送失败也不会丢失已报告用量。
    *turn.total_usage += usage.unwrap_or_default();
    let result = match result {
        Err(error @ LoopError::Observation(_)) => return Err(error),
        result => result,
    };
    // 压缩只进入轮次账单，返回的 usage 保留模型主请求原值。
    let billed = match (turn.compaction_usage, usage) {
        (Some(cost), Some(sampled)) => Some(cost + sampled),
        (cost, sampled) => cost.or(sampled),
    };
    let outcome = match &result {
        Ok(TurnEnd::Finished(response)) => {
            let decision = turn
                .hooks
                .on_turn_end(TurnEndParams {
                    session_id: turn.session_id,
                    turn: turn.index,
                    turn_usage: billed.unwrap_or_default(),
                    total_usage: *turn.total_usage,
                    has_tool_use: response.tool_count != 0,
                    context_compacted: turn.context_compacted,
                    stop_reason: response.stop_reason,
                    duration_ms,
                    context: turn.context,
                })
                .await;
            if hook == HookDecision::Proceed {
                hook = decision;
            }
            TurnOutcome::Finished(response.stop_reason)
        }
        Ok(TurnEnd::Interrupted(reason)) => TurnOutcome::Interrupted(*reason),
        Ok(TurnEnd::ModelFailed(error, _)) => {
            hook = turn
                .hooks
                .on_turn_error(TurnErrorParams {
                    session_id: turn.session_id,
                    turn: turn.index,
                    error,
                    partial_usage: usage,
                    duration_ms,
                    context: turn.context,
                })
                .await;
            TurnOutcome::Failed(model_failure(error))
        }
        Err(error) => TurnOutcome::Failed(Box::new(TurnFailure::Internal(error.into()))),
    };
    let event = Event::TurnEnded(TurnEnded {
        turn: turn.index,
        outcome,
        usage: billed,
        duration_ms,
    });
    emit_observation(turn.observation, event).await?;
    Ok(TurnResult {
        end: result?,
        usage,
        hook,
    })
}
