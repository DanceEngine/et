//! 工具准入、流式执行通知和结果写回。

use std::sync::Arc;

use aelita_events::{
    Event, ToolCall, ToolCallCompleted, ToolPermissionDecided, ToolPosition, TurnInterruptReason,
    emit_observation,
};
use aelita_hooks::{
    HookDecision, PostToolAction, PostToolParams, PreToolAction, PreToolParams, ToolDeniedParams,
};
use aelita_permission::{
    AutoReviewer, Decision, Denial, PermissionEngine, PermissionRequest, PermissionSession,
};
use aelita_tool_executor::{ExecutionPhase, ToolExecutionResult, ToolExecutor, ToolSet};
use aelita_types::basic_types::{ToolDenialSource, ToolUse};
use aelita_types::context::ToolResultItem;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::{Turn, TurnTools};
use crate::LoopError;

/// 批次独占执行器，权限检查与实际执行共享同一份工具定义。
pub(super) struct Batch<'a, C> {
    definitions: Arc<ToolSet<C>>,
    permission: &'a mut PermissionSession,
    approvals: Option<&'a mpsc::Sender<PermissionRequest>>,
    reviewer: Option<&'a dyn AutoReviewer>,
    pub executor: ToolExecutor,
    pub stop: CancellationToken,
    pub interrupted: Option<TurnInterruptReason>,
    pub denied: Vec<ToolExecutionResult>,
}

/// 同一份工具目录用于权限分析和实际执行。回调直接等待宿主的事件通道。
pub(super) fn start<'a, C: Send + 'static>(
    turn: &Turn<'_>,
    tools: TurnTools<'a, C>,
) -> Batch<'a, C> {
    let TurnTools {
        mut execution,
        permission,
        approvals,
        reviewer,
    } = tools;
    let definitions = Arc::clone(&execution.tools);
    let stop = execution.cancellation.child_token();
    execution.cancellation = stop.clone();
    let on_closed = stop.clone();
    let observation = turn.observation.clone();
    let index = turn.index;
    let request_id = turn.request_id;
    let executor = ToolExecutor::new(execution, move |info| {
        let position = ToolPosition {
            turn: index,
            request_id,
            order: info.order,
        };
        let event = match info.phase {
            ExecutionPhase::Before(_) => Event::ToolCallStarted(position),
            ExecutionPhase::After(end) => Event::ToolCallCompleted(ToolCallCompleted {
                position,
                result: end.tool_result.clone(),
                duration_ms: end.duration_ms,
                background_task_id: None,
            }),
        };
        let sender = observation.clone();
        let stop = on_closed.clone();
        async move {
            // 观测端关闭时停止本批，后续轮次事件返回通道错误。
            if sender.send(event).await.is_err() {
                stop.cancel();
            }
        }
    });
    Batch {
        definitions,
        permission,
        approvals,
        reviewer,
        executor,
        stop,
        interrupted: None,
        denied: Vec::new(),
    }
}

/// 原始参数保留在助手消息中，改写只影响权限检查和实际执行。
async fn prepare(turn: &mut Turn<'_>, tool: &mut ToolUse) -> Option<Denial> {
    let action = turn
        .hooks
        .on_pre_tool_use(PreToolParams {
            session_id: turn.session_id,
            turn: turn.index,
            tool_call_id: &tool.id,
            tool_name: &tool.name,
            input: &tool.input,
            raw_arguments: tool.raw_arguments.as_deref(),
            context: turn.context,
        })
        .await;
    match action {
        PreToolAction::Proceed => None,
        PreToolAction::RewriteInput(input) => {
            tool.input = input;
            tool.raw_arguments = None;
            None
        }
        PreToolAction::Deny(reason) => Some(Denial {
            source: ToolDenialSource::Hook,
            reason,
            ends_turn: false,
        }),
    }
}

/// 每个完整工具块只裁决一次。放行后立即入队，拒绝项直接保留配对结果。
pub(super) async fn admit<C>(
    turn: &mut Turn<'_>,
    batch: &mut Batch<'_, C>,
    order: usize,
    mut tool: ToolUse,
) -> Result<(), LoopError> {
    let position = ToolPosition {
        turn: turn.index,
        request_id: turn.request_id,
        order,
    };
    let blocked = if batch.interrupted.is_some() || turn.cancel.is_cancelled() {
        Some(Denial {
            source: ToolDenialSource::Cancelled,
            reason: "本轮已中断".into(),
            ends_turn: false,
        })
    } else {
        prepare(turn, &mut tool).await
    };
    emit_observation(
        turn.observation,
        Event::ToolCallPrepared(ToolCall {
            position,
            call: tool.clone(),
        }),
    )
    .await?;
    let outcome = match blocked {
        Some(denial) => Ok(Decision::DoNotExecute(denial)),
        None => {
            PermissionEngine {
                session: batch.permission,
                tools: batch.definitions.registry(),
                history: turn.context,
                cancel: turn.cancel,
                approvals: batch.approvals,
                reviewer: batch.reviewer,
            }
            .check(&tool)
            .await
        }
    };
    let decision = ToolPermissionDecided { position, outcome };
    match &decision.outcome {
        Ok(Decision::Execute(_)) => {
            emit_observation(turn.observation, Event::ToolPermissionDecided(decision)).await?;
            batch.executor.add(order, tool).await?;
        }
        Ok(Decision::DoNotExecute(denial)) => {
            if denial.ends_turn {
                batch.interrupted = Some(TurnInterruptReason::PermissionRejected);
                batch.stop.cancel();
            }
            let tool_result = denied(turn, &tool, denial.source, &denial.reason).await;
            batch.denied.push(ToolExecutionResult {
                order,
                tool_use: tool,
                tool_result,
                duration_ms: None,
            });
            emit_observation(turn.observation, Event::ToolPermissionDecided(decision)).await?;
        }
        Err(error) => {
            let failure = LoopError::Permission(tool.id, error.to_string());
            emit_observation(turn.observation, Event::ToolPermissionDecided(decision)).await?;
            return Err(failure);
        }
    }
    Ok(())
}

async fn denied(
    turn: &mut Turn<'_>,
    tool: &ToolUse,
    source: ToolDenialSource,
    reason: &str,
) -> ToolResultItem {
    turn.hooks
        .on_tool_denied(ToolDeniedParams {
            session_id: turn.session_id,
            turn: turn.index,
            tool_call_id: &tool.id,
            tool_name: &tool.name,
            input: &tool.input,
            source,
            reason: Some(reason),
        })
        .await;
    ToolResultItem::deny(tool.id.clone(), source, reason)
}

/// 对实际启动的工具执行后置 Hook，返回需要在写回事件中携带的替换内容。
pub(super) async fn post_tool(
    turn: &mut Turn<'_>,
    record: &mut ToolExecutionResult,
    hook: &mut HookDecision,
) -> Option<ToolResultItem> {
    let tool = &record.tool_use;
    let result = &mut record.tool_result;
    let Some(duration_ms) = record.duration_ms else {
        return Some(result.clone());
    };
    let action = turn
        .hooks
        .on_post_tool_use(PostToolParams {
            session_id: turn.session_id,
            turn: turn.index,
            tool_call_id: &tool.id,
            tool_name: &tool.name,
            input: &tool.input,
            output: &result.content,
            is_error: result.is_error,
            duration_ms,
            context: turn.context,
        })
        .await;
    match action {
        PostToolAction::Proceed => None,
        PostToolAction::ReplaceOutput(content) => {
            result.content = content;
            Some(result.clone())
        }
        PostToolAction::Deny(reason) => {
            *result = denied(turn, tool, ToolDenialSource::Hook, &reason).await;
            Some(result.clone())
        }
        PostToolAction::Abort(reason) => {
            if *hook == HookDecision::Proceed {
                *hook = HookDecision::Abort(reason);
            }
            None
        }
    }
}
