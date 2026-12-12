//! 一次模型请求。采样器负责解码和用量统计，单轮只消费完整工具块、终态消息和失败信封。

use aelita_events::{
    CancelReason, Event, ModelCancellationRequested, ModelError, ModelRequestStarted,
    RecoveryReason, Sampling, emit_observation,
};
use aelita_protocol_serialization::{SerializationRequest, serialize_request_bytes};
use aelita_sampler::{
    AssistantItem, ContentBlock, HttpRequestSpec, RequestFailure, ResponseDecode, ResponseMode,
    SamplerEnvelope, SamplerMailAddr, SamplerRequest, StreamContentBlock, StreamEvent,
    TransportError,
};
use aelita_types::protocol::{ApiProtocol, StopReason, Usage};
use tokio::sync::mpsc;

use super::{Turn, TurnRequest, tools};
use crate::{LoopError, recovery};

/// 请求序列化与响应解码必须使用同一协议、模型和流模式。
pub(crate) fn protocol(request: &TurnRequest<'_>) -> Result<ApiProtocol, LoopError> {
    match &request.options.decode {
        ResponseDecode::Protocol(decode) => {
            let streaming = request.options.response_mode == ResponseMode::SseStream;
            if decode.model_id != *request.inference.model || streaming != request.inference.stream
            {
                return Err(LoopError::RequestMismatch);
            }
            Ok(decode.protocol)
        }
        ResponseDecode::Raw => Err(LoopError::RawResponse),
    }
}

/// 用调用方的邮箱提交一次，响应通道直接交给流消费函数。
pub(super) async fn submit(
    sampler: &SamplerMailAddr,
    turn: &mut Turn<'_>,
    request: TurnRequest<'_>,
    protocol: ApiProtocol,
) -> Result<mpsc::Receiver<SamplerEnvelope>, LoopError> {
    let body = serialize_request_bytes(
        protocol,
        &SerializationRequest::new(turn.context, request.inference),
    )?;
    let (tx, rx) = mpsc::channel(request.channel_capacity.into_inner());
    let payload = HttpRequestSpec {
        path: request.path,
        headers: request.headers,
        body,
    };
    let started = ModelRequestStarted {
        turn: turn.index,
        request_id: turn.request_id,
        model_id: request.inference.model.clone(),
        protocol,
        mode: request.options.response_mode,
        attempt: 1,
    };
    let sampling = SamplerRequest::with_options(
        turn.request_id,
        request.endpoint,
        payload,
        tx,
        request.options,
    );
    emit_observation(turn.observation, Event::ModelRequestStarted(started)).await?;
    sampler.submit(sampling).await?;
    Ok(rx)
}

/// 采样结果只描述本次回复。上下文写入范围和工具数在提交历史时确定。
pub(super) enum Reply {
    Message(Vec<AssistantItem>, Option<StopReason>, bool),
    Cancelled,
    Failed(ModelError, Option<RecoveryReason>),
}

/// 流式工具在完整块到达时立即提交，终态消息保留模型给出的原始参数。
pub(super) async fn consume<C>(
    turn: &mut Turn<'_>,
    mut rx: mpsc::Receiver<SamplerEnvelope>,
    mode: ResponseMode,
    batch: &mut tools::Batch<'_, C>,
    usage: &mut Option<Usage>,
) -> Result<Reply, LoopError> {
    let mut message = None;
    // 只给完整工具调用编号，拒绝项也占一个位置。
    let mut order = 0;
    loop {
        let envelope = tokio::select! {
            biased;
            () = turn.cancel.cancelled() => {
                rx.close();
                let event = ModelCancellationRequested {
                    turn: turn.index,
                    request_id: turn.request_id,
                    reason: CancelReason::Other,
                };
                emit_observation(turn.observation, Event::ModelCancellationRequested(event)).await?;
                return Ok(Reply::Cancelled);
            }
            next = rx.recv() => next.ok_or(LoopError::ResponseClosed)?,
        };
        let mut sampling = Sampling {
            turn: turn.index,
            envelope,
        };
        let call = match sampling.envelope.outcome {
            Err(failure) => {
                *usage = failure.received_usage;
                let reply = match failure.as_ref() {
                    RequestFailure {
                        error:
                            TransportError::ActorClosed
                            | TransportError::QueueFull { .. }
                            | TransportError::EvictedFromQueue,
                        ..
                    } => return Err(failure.error.into()),
                    RequestFailure {
                        error: TransportError::Cancelled,
                        ..
                    } => Reply::Cancelled,
                    RequestFailure { error, .. } => {
                        // 已经提交的工具可能产生了副作用，禁止自动重放这次失败的请求。
                        let reason = if order == 0 {
                            recovery::reason(&failure, turn.context.has_images())
                        } else {
                            None
                        };
                        Reply::Failed(ModelError::from(error), reason)
                    }
                };
                sampling.envelope.outcome = Err(failure);
                emit_observation(turn.observation, Event::Sampler(sampling)).await?;
                return Ok(reply);
            }
            Ok(StreamEvent::ContentBlock(StreamContentBlock {
                block: ContentBlock::ToolUse(ref tool),
                ..
            })) => Some(tool.clone()),
            Ok(StreamEvent::Message(ref reply)) => {
                *usage = reply.usage;
                message = Some((reply.messages.clone(), reply.stop_reason, reply.complete));
                None
            }
            Ok(StreamEvent::StreamEnded(_)) => {
                emit_observation(turn.observation, Event::Sampler(sampling)).await?;
                break;
            }
            Ok(
                StreamEvent::StreamStarted(_)
                | StreamEvent::ContentBlock(_)
                | StreamEvent::ModelMetadata(_)
                | StreamEvent::FirstToken(_)
                | StreamEvent::Delta(_)
                | StreamEvent::Retrying(_)
                | StreamEvent::DoomLoopSignals(_)
                | StreamEvent::RawSse(_)
                | StreamEvent::RawBody(_),
            ) => None,
        };
        emit_observation(turn.observation, Event::Sampler(sampling)).await?;
        let Some(tool) = call else { continue };
        tools::admit(turn, batch, order, tool).await?;
        order += 1;
    }

    let (messages, stop_reason, complete) = message.ok_or(LoopError::ResponseClosed)?;
    // 非流式请求只有终态消息，没有单独的完整块事件。
    if mode == ResponseMode::UnaryBytes {
        for (order, tool) in messages
            .iter()
            .flat_map(AssistantItem::tool_uses)
            .enumerate()
        {
            tools::admit(turn, batch, order, tool.clone()).await?;
        }
    }
    Ok(Reply::Message(messages, stop_reason, complete))
}
