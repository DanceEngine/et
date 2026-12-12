//! 只执行一轮。外层持有采样器、会话数据和是否继续的决定。

mod lifecycle;
pub(crate) mod sampling;
mod tools;

use std::collections::HashSet;
use std::ops::Range;
use std::sync::Arc;
use std::time::Instant;

use aelita_events::{
    Event, ModelError, Observation, RecoveryReason, ToolPosition, ToolResultCommitted,
    TurnInterruptReason, emit_observation,
};
use aelita_hooks::{Hook, HookDecision};
use aelita_permission::{AutoReviewer, PermissionRequest, PermissionSession};
use aelita_protocol_serialization::InferenceConfig;
use aelita_sampler::{AssistantItem, Endpoint, RequestOptions, SamplerMailAddr};
use aelita_tool_executor::{ExecutionConfig, ToolExecutionResult};
use aelita_types::context::{Context, ConversationItem};
use aelita_types::id::{ChannelCapacity, PromptId, RequestId, SessionId, Timestamp, TurnIndex};
use aelita_types::protocol::{StopReason, Usage};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::LoopError;
use sampling::Reply;

/// 本轮独占借用会话的可变数据。历史已经包含触发本轮的输入。
pub struct Turn<'a> {
    pub session_id: SessionId,
    pub index: TurnIndex,
    pub request_id: RequestId,
    pub started_at: Timestamp,
    /// 会话账本已包含轮前费用，单轮只累加主请求实际报告的用量。
    pub total_usage: &'a mut Usage,
    /// 轮前的压缩尝试可能产生费用，即使没有提交新上下文。
    pub compaction_usage: Option<Usage>,
    pub context_compacted: bool,
    pub context: &'a mut Context,
    /// Hook 注入的提示标识由会话分配。
    pub next_prompt_id: fn() -> PromptId,
    pub injection_keys: &'a mut HashSet<String>,
    pub hooks: &'a mut dyn Hook,
    pub observation: &'a Observation,
    pub cancel: &'a CancellationToken,
}

/// 模型、系统提示和可见工具由调用方选定。协议取自 options.decode。
#[derive(Clone)]
pub struct TurnRequest<'a> {
    pub inference: &'a InferenceConfig<'a>,
    pub endpoint: Arc<Endpoint>,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub options: RequestOptions,
    pub channel_capacity: ChannelCapacity,
}

/// 每批独占资源移交执行器，权限检查借用同一批的工具目录。
pub struct TurnTools<'a, C> {
    /// 宿主传入本轮取消令牌或其子令牌，执行器在排队和运行期间直接响应取消。
    pub execution: ExecutionConfig<C>,
    pub permission: &'a mut PermissionSession,
    pub approvals: Option<&'a mpsc::Sender<PermissionRequest>>,
    pub reviewer: Option<&'a dyn AutoReviewer>,
}

#[derive(Debug)]
pub struct TurnCompletion {
    pub stop_reason: Option<StopReason>,
    pub complete: bool,
    /// 只覆盖本轮写入的助手消息，紧接着是按原始调用顺序排列的工具结果。
    pub assistant_range: Range<usize>,
    pub tool_count: usize,
}

#[derive(Debug)]
pub enum TurnEnd {
    Finished(TurnCompletion),
    Interrupted(TurnInterruptReason),
    ModelFailed(ModelError, Option<RecoveryReason>),
}

#[derive(Debug)]
pub struct TurnResult {
    pub end: TurnEnd,
    pub usage: Option<Usage>,
    /// 保留 Hook 的停止理由和本轮的真实结果，供外层分别处理。
    pub hook: HookDecision,
}

/// 使用外部邮箱提交一次请求。工具结果、暂停和长度截断都交回调用方。
pub async fn run_turn<C: Send + 'static>(
    sampler: &SamplerMailAddr,
    mut turn: Turn<'_>,
    request: TurnRequest<'_>,
    tools: TurnTools<'_, C>,
) -> Result<TurnResult, LoopError> {
    let started = Instant::now();
    emit_observation(turn.observation, Event::TurnStarted(turn.index)).await?;
    let mut usage = None;
    let mut hook = HookDecision::Proceed;
    let end = run_request(sampler, &mut turn, request, tools, &mut usage, &mut hook).await;
    lifecycle::finish(turn, end, usage, hook, started.elapsed().into()).await
}

/// 本轮只提交一次模型请求，完整工具块在收流过程中直接派发。
async fn run_request<C: Send + 'static>(
    sampler: &SamplerMailAddr,
    turn: &mut Turn<'_>,
    request: TurnRequest<'_>,
    tools: TurnTools<'_, C>,
    usage: &mut Option<Usage>,
    hook: &mut HookDecision,
) -> Result<TurnEnd, LoopError> {
    if turn.cancel.is_cancelled() {
        return Ok(TurnEnd::Interrupted(TurnInterruptReason::Cancelled));
    }
    let protocol = sampling::protocol(&request)?;
    *hook = lifecycle::start(turn, request.inference.model, protocol).await?;
    if *hook != HookDecision::Proceed {
        return Ok(TurnEnd::Interrupted(TurnInterruptReason::HookAborted));
    }

    // 先提交请求，再由本轮持有执行器和待写回的助手消息。
    let mode = request.options.response_mode;
    let rx = tokio::select! {
        biased;
        () = turn.cancel.cancelled() => return Ok(TurnEnd::Interrupted(TurnInterruptReason::Cancelled)),
        result = sampling::submit(sampler, turn, request, protocol) => result?,
    };
    let mut batch = tools::start(turn, tools);
    let reply = sampling::consume(turn, rx, mode, &mut batch, usage).await;

    // 失败和取消也要回收流中已启动的工具，只有完整回复能写入本轮历史。
    let keep = match &reply {
        Ok(Reply::Message(..)) => true,
        Ok(Reply::Cancelled | Reply::Failed(..)) | Err(_) => false,
    };
    if !keep {
        batch.stop.cancel();
    }
    let mut results = batch.executor.wait_all().await?;
    if !batch.denied.is_empty() {
        results.extend(batch.denied);
        results.sort_unstable_by_key(|entry| entry.order);
    }
    if !keep {
        for result in &results {
            let position = ToolPosition {
                turn: turn.index,
                request_id: turn.request_id,
                order: result.order,
            };
            emit_observation(turn.observation, Event::ToolResultDiscarded(position)).await?;
        }
    }
    let (messages, stop_reason, complete) = match reply? {
        Reply::Message(messages, stop_reason, complete) => (messages, stop_reason, complete),
        Reply::Cancelled => return Ok(TurnEnd::Interrupted(TurnInterruptReason::Cancelled)),
        Reply::Failed(error, reason) => return Ok(TurnEnd::ModelFailed(error, reason)),
    };

    let tool_count = results.len();
    let assistant_range = commit(turn, messages, results, hook).await?;
    match batch.interrupted {
        Some(reason) => Ok(TurnEnd::Interrupted(reason)),
        None if turn.cancel.is_cancelled() => {
            Ok(TurnEnd::Interrupted(TurnInterruptReason::Cancelled))
        }
        None => Ok(TurnEnd::Finished(TurnCompletion {
            stop_reason,
            complete,
            assistant_range,
            tool_count,
        })),
    }
}

/// 按调用顺序写入本轮历史，完成整批写回后再发送提交事件。
async fn commit(
    turn: &mut Turn<'_>,
    messages: Vec<AssistantItem>,
    mut results: Vec<ToolExecutionResult>,
    hook: &mut HookDecision,
) -> Result<Range<usize>, LoopError> {
    let start = turn.context.len();
    turn.context
        .extend(messages.into_iter().map(ConversationItem::Assistant));
    let assistant_range = start..turn.context.len();

    let mut commits = Vec::with_capacity(results.len());
    for record in &mut results {
        let replacement = tools::post_tool(turn, record, hook).await;
        let position = ToolPosition {
            turn: turn.index,
            request_id: turn.request_id,
            order: record.order,
        };
        commits.push(ToolResultCommitted {
            position,
            replacement,
        });
    }
    turn.context.extend(
        results
            .into_iter()
            .map(|entry| ConversationItem::ToolResult(entry.tool_result)),
    );

    if !assistant_range.is_empty() {
        emit_observation(turn.observation, Event::AssistantCommitted(turn.request_id)).await?;
    }
    for event in commits {
        emit_observation(turn.observation, Event::ToolResultCommitted(event)).await?;
    }
    Ok(assistant_range)
}
