//! 对齐 Sampler 的三种公开入口。采样器决定哪些字段会产生事件，这里只关联轮次和请求。

pub use aelita_sampler::{
    Annotation, CanonicalErrorKind, CompletedMessage, DeltaEvent, RequestFailure, ResponseMode,
    RetryReason, SamplerEnvelope, StreamEvent, TransportError, UnaryResponse,
};
use aelita_types::id::{DurationMs, ModelId, RequestId, TurnIndex};
use aelita_types::protocol::ApiProtocol;

/// 在提交给采样器前发出，覆盖尚未收到响应头就失败或取消的请求。
#[derive(Debug)]
pub struct ModelRequestStarted {
    pub turn: TurnIndex,
    pub request_id: RequestId,
    pub model_id: ModelId,
    pub protocol: ApiProtocol,
    pub mode: ResponseMode,
    /// 同一轮内 Agent 发起的第几次采样。传输层尝试次数见 Sampler 的 Retrying。
    pub attempt: u32,
}

/// Actor 的成功和失败信封原样移交。Message 表示采样消息，StreamEnded 表示传输结束。
#[derive(Debug)]
pub struct Sampling {
    pub turn: TurnIndex,
    pub envelope: SamplerEnvelope,
}

impl Sampling {
    /// 直调流没有 Actor 的计时和累计信号。错误自带的用量和触发信号保留在原始错误上。
    #[must_use]
    pub fn from_stream(
        turn: TurnIndex,
        request_id: RequestId,
        item: Result<StreamEvent, TransportError>,
    ) -> Self {
        let outcome = item.map_err(|error| {
            Box::new(RequestFailure {
                received_usage: error.received_usage(),
                error,
                metrics: None,
                doom_loop_signals: Vec::new(),
            })
        });
        Self {
            turn,
            envelope: SamplerEnvelope {
                request_id,
                outcome,
            },
        }
    }

    /// 非流式直调只展开实际返回的事件，保留缺失的元数据和消息完整性标记。
    pub fn from_unary(
        turn: TurnIndex,
        request_id: RequestId,
        response: Result<UnaryResponse, TransportError>,
    ) -> impl Iterator<Item = Self> {
        let events = match response {
            Ok(response) => [
                Some(Ok(StreamEvent::StreamStarted(response.started))),
                response.metadata.map(StreamEvent::ModelMetadata).map(Ok),
                Some(Ok(StreamEvent::Message(response.message))),
                Some(Ok(StreamEvent::StreamEnded(response.ended))),
            ],
            Err(error) => [Some(Err(error)), None, None, None],
        };
        events
            .into_iter()
            .flatten()
            .map(move |item| Self::from_stream(turn, request_id, item))
    }

    /// 整组 Delta 只供实时展示。原始模式下 RawSse 或 RawBody 是唯一的响应内容。
    pub(crate) const fn requires_delivery(&self) -> bool {
        match &self.envelope.outcome {
            Err(_) => true,
            Ok(StreamEvent::Delta(_)) => false,
            Ok(
                StreamEvent::StreamStarted(_)
                | StreamEvent::ModelMetadata(_)
                | StreamEvent::FirstToken(_)
                | StreamEvent::ContentBlock(_)
                | StreamEvent::Message(_)
                | StreamEvent::Retrying(_)
                | StreamEvent::DoomLoopSignals(_)
                | StreamEvent::RawSse(_)
                | StreamEvent::RawBody(_)
                | StreamEvent::StreamEnded(_),
            ) => true,
        }
    }
}

/// 采样器只报告取消结果，具体发起原因由发起取消的一方提供。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelReason {
    UserAbort,
    Timeout,
    Superseded,
    SessionClosed,
    Other,
}

#[derive(Debug)]
pub struct ModelCancellationRequested {
    pub turn: TurnIndex,
    pub request_id: RequestId,
    pub reason: CancelReason,
}

/// Agent 根据上一次采样的结果决定如何重试，下一次请求会获得新的请求标识。
#[derive(Debug)]
pub struct ModelRequestRetrying {
    pub turn: TurnIndex,
    pub request_id: RequestId,
    pub reason: RecoveryReason,
    pub attempt: u32,
    pub max_attempts: u32,
    pub delay_ms: DurationMs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryReason {
    HookRequested,
    ImageRemoved,
    ContextCompacted,
    InvalidToolArguments,
    ToolArgumentsTruncated,
    DoomLoop,
    Overloaded,
    Backoff,
    UnaryFallback,
}
